//! Type checker for definition resolution.
//!
//! Uses the binder and type inference to resolve what definition
//! a given AST node refers to. Critical for accurate field renaming.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tower_lsp::lsp_types::Url;
use tree_sitter::{Node, Tree};

use crate::binder::{bind_tree, SymbolLinks};
use crate::inference::{infer_file, InferenceResult, InferenceScope, TypeModules};
use crate::module_header::{self, ExposingInfo};
use crate::parser::parse_elm;
use crate::types::{Type, UnionType};
use declared_records::DeclaredRecords;
use expression_types::InfixDeclaration;

mod declared_records;
mod expression_types;

/// Result of finding a definition
#[derive(Debug, Clone)]
pub struct DefinitionResult {
    /// The symbol that was found
    pub symbol: Option<FieldDefinition>,
    /// The type at this location
    pub ty: Option<Type>,
}

/// A field definition with its location
#[derive(Debug, Clone)]
pub struct FieldDefinition {
    pub name: String,
    pub node_id: usize,
    pub type_alias_name: Option<String>,
    pub type_alias_node_id: Option<usize>,
    pub module_name: String,
    pub uri: String,
}

/// Target type alias info for filtering structural matches
#[derive(Debug, Clone)]
pub struct TargetTypeAlias {
    pub name: String,
    pub module: String,
}

/// The two kinds of type that a module declares
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TypeKind {
    /// `type alias Size = …`
    Alias,
    /// `type Shape = …`, with its variants
    Custom,
}

impl TypeKind {
    fn keyword(self) -> &'static str {
        match self {
            TypeKind::Alias => "type alias",
            TypeKind::Custom => "type",
        }
    }

    fn declaration(self) -> &'static str {
        match self {
            TypeKind::Alias => "type_alias_declaration",
            TypeKind::Custom => "type_declaration",
        }
    }
}

/// What the type checker keeps of one file: its source. The parse tree, the
/// symbol links and the types of its expressions are worked out the first
/// time a question needs them, and kept from then on. Most tools ask about
/// the file of the call alone, while keeping all of them for every file of a
/// large project took seconds and gigabytes.
struct IndexedFile {
    source: String,
    tree: OnceLock<Option<Tree>>,
    symbol_links: OnceLock<Option<SymbolLinks>>,
    type_modules: OnceLock<Option<TypeModules>>,
    inference: OnceLock<Option<InferenceResult>>,
    declarable: OnceLock<DeclarableNames>,
    /// The custom type of each variant that the file declares
    variants: OnceLock<HashMap<String, UnionType>>,
    /// The operators that the file declares with `infix`
    infixes: OnceLock<HashMap<String, InfixDeclaration>>,
}

/// The names under which a file's text may declare a type or a variant: the
/// word after each `type alias`, each `type`, and each `=` or `|`. A file
/// declares one only under a name among them, so that a lookup parses only
/// the files that have it, and reads the text of each once.
struct DeclarableNames {
    aliases: HashSet<String>,
    custom_types: HashSet<String>,
    variants: HashSet<String>,
}

impl DeclarableNames {
    fn of(source: &str) -> Self {
        let words_after = |ends: Vec<usize>| -> HashSet<String> {
            ends.into_iter()
                .map(|end| {
                    let rest = source[end..].trim_start();
                    let length = rest
                        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .unwrap_or(rest.len());
                    &rest[..length]
                })
                .filter(|word| !word.is_empty())
                .map(String::from)
                .collect()
        };
        let after = |keyword: &str| {
            words_after(
                source
                    .match_indices(keyword)
                    .map(|(at, _)| at + keyword.len())
                    .collect(),
            )
        };
        Self {
            aliases: after(TypeKind::Alias.keyword()),
            custom_types: after(TypeKind::Custom.keyword()),
            variants: words_after(
                source
                    .match_indices(['=', '|'])
                    .map(|(at, _)| at + 1)
                    .collect(),
            ),
        }
    }

    fn may_declare_type(&self, kind: TypeKind, name: &str) -> bool {
        match kind {
            TypeKind::Alias => self.aliases.contains(name),
            TypeKind::Custom => self.custom_types.contains(name),
        }
    }
}

impl IndexedFile {
    fn new(source: &str) -> Self {
        Self {
            source: source.to_string(),
            tree: OnceLock::new(),
            symbol_links: OnceLock::new(),
            type_modules: OnceLock::new(),
            inference: OnceLock::new(),
            declarable: OnceLock::new(),
            variants: OnceLock::new(),
            infixes: OnceLock::new(),
        }
    }

    fn tree(&self) -> Option<&Tree> {
        self.tree.get_or_init(|| parse_elm(&self.source)).as_ref()
    }

    fn symbol_links(&self) -> Option<&SymbolLinks> {
        self.symbol_links
            .get_or_init(|| self.tree().map(|tree| bind_tree(&self.source, tree)))
            .as_ref()
    }

    fn declarable(&self) -> &DeclarableNames {
        self.declarable
            .get_or_init(|| DeclarableNames::of(&self.source))
    }

    /// The declaration of the type called `name` of that kind in the file.
    /// The text is looked at first, so that only a file that may declare it
    /// is parsed.
    fn type_declaration(&self, kind: TypeKind, name: &str) -> Option<Node<'_>> {
        if !self.declarable().may_declare_type(kind, name) {
            return None;
        }
        let root = self.tree()?.root_node();
        let mut cursor = root.walk();
        let declaration = root.children(&mut cursor).find(|child| {
            child.kind() == kind.declaration()
                && child
                    .child_by_field_name("name")
                    .is_some_and(|n| &self.source[n.byte_range()] == name)
        });
        declaration
    }

    /// Whether the text may declare a variant called `name`, written after
    /// `=` or `|`. Only a file that may is parsed.
    fn may_declare_variant(&self, name: &str) -> bool {
        self.declarable().variants.contains(name)
    }

    fn type_modules(&self) -> Option<&TypeModules> {
        self.type_modules
            .get_or_init(|| self.tree().map(|tree| TypeModules::of(tree, &self.source)))
            .as_ref()
    }

    fn inference(&self, uri: &str) -> Option<&InferenceResult> {
        self.inference
            .get_or_init(|| self.tree().map(|tree| infer_file(&self.source, tree, uri)))
            .as_ref()
    }
}

/// The first parameter of a function type
fn unfold_first_param(ty: &Type) -> Option<Type> {
    match ty {
        Type::Function(function) => function.params.first().cloned(),
        _ => None,
    }
}

/// Type checker that resolves definitions using type inference
pub struct TypeChecker {
    /// The indexed files by URI
    files: HashMap<String, IndexedFile>,
    /// The module and the file of each type of a kind that the project
    /// declares under a name, worked out the first time a question needs it,
    /// until a file changes. A field rename asks for the same few names at
    /// each of its uses.
    declared: Mutex<Declarers>,
    /// The records that the project declares, read the first time a question
    /// that tells a record by its fields needs them, until a file changes
    records: Mutex<Option<Arc<DeclaredRecords>>>,
    /// The files of each module of the project, by its name, read the first
    /// time a question looks for a module, until a file changes
    modules: Mutex<Option<Arc<ModuleFiles>>>,
    /// The type that each alias declaration writes, with its type
    /// variables, read the first time a question needs it, until a file
    /// changes
    aliases: Mutex<DeclaredAliases>,
    /// The modules of the project's packages, by name, read the first time
    /// a question needs one of their annotations
    packages: HashMap<String, PackageModule>,
    /// The name of the package module of each file
    package_files: HashMap<String, String>,
    /// The answers to the questions about the expressions of each file, the
    /// type of an expression and the type that its place asks of it, until a
    /// file changes. The uses of a field are in a few functions, whose
    /// expressions each of them asks about again.
    answers: Mutex<HashMap<String, expression_types::Answers>>,
}

/// The module and the file of each type of a kind and a name
type Declarers = HashMap<(TypeKind, String), Vec<(String, String)>>;

/// The files of each module, by its name
type ModuleFiles = HashMap<String, Vec<String>>;

/// The alias declarations of each file, by their declarations
type DeclaredAliases = HashMap<String, HashMap<usize, Arc<DeclaredAlias>>>;

/// The type that an alias declaration writes, and its type variables
struct DeclaredAlias {
    body: Arc<Type>,
    parameters: Vec<String>,
}

/// What `mutex` keeps, also where a thread panicked while it held it
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What `mutex` keeps, to change without locking it, as its owner can
fn kept<T>(mutex: &mut Mutex<T>) -> &mut T {
    mutex
        .get_mut()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A module of one of the project's packages: its file, which is read only
/// for the types of its values
struct PackageModule {
    uri: String,
    path: PathBuf,
    file: OnceLock<Option<IndexedFile>>,
}

impl PackageModule {
    fn file(&self) -> Option<&IndexedFile> {
        self.file
            .get_or_init(|| {
                std::fs::read_to_string(&self.path)
                    .ok()
                    .map(|source| IndexedFile::new(&source))
            })
            .as_ref()
    }
}

impl TypeChecker {
    pub fn new() -> Self {
        Self {
            files: HashMap::new(),
            declared: Mutex::new(HashMap::new()),
            records: Mutex::new(None),
            modules: Mutex::new(None),
            aliases: Mutex::new(HashMap::new()),
            packages: HashMap::new(),
            package_files: HashMap::new(),
            answers: Mutex::new(HashMap::new()),
        }
    }

    /// Make the modules of the project's packages known, by the file of
    /// each, so that the types of their values follow from their annotations
    pub fn know_packages(&mut self, modules: &HashMap<String, PathBuf>) {
        self.packages = modules
            .iter()
            .filter_map(|(module, path)| {
                let uri = Url::from_file_path(path).ok()?.to_string();
                let file = OnceLock::new();
                Some((
                    module.clone(),
                    PackageModule {
                        uri,
                        path: path.clone(),
                        file,
                    },
                ))
            })
            .collect();
        self.package_files = self
            .packages
            .iter()
            .map(|(module, package)| (package.uri.clone(), module.clone()))
            .collect();
    }

    /// The file at `uri`: one of the project, or a module of a package
    fn file(&self, uri: &str) -> Option<&IndexedFile> {
        self.files.get(uri).or_else(|| {
            let module = self.package_files.get(uri)?;
            self.packages.get(module)?.file()
        })
    }

    /// Index a file for type checking
    pub fn index_file(&mut self, uri: &str, source: &str) {
        self.files.insert(uri.to_string(), IndexedFile::new(source));
        self.forget_declarers();
    }

    /// What the caches of the questions keep no longer holds once a file
    /// changes
    fn forget_declarers(&mut self) {
        kept(&mut self.answers).clear();
        kept(&mut self.declared).clear();
        *kept(&mut self.records) = None;
        *kept(&mut self.modules) = None;
        kept(&mut self.aliases).clear();
    }

    /// The module and the file of each type called `name` of that kind
    fn declarers(&self, kind: TypeKind, name: &str) -> Vec<(String, String)> {
        let lookup = (kind, name.to_string());
        if let Some(found) = lock(&self.declared).get(&lookup) {
            return found.clone();
        }
        let found: Vec<(String, String)> = self
            .files
            .iter()
            .filter(|(_, file)| file.type_declaration(kind, name).is_some())
            .map(|(uri, file)| (self.get_module_name(uri, &file.source), uri.clone()))
            .collect();
        lock(&self.declared).insert(lookup, found.clone());
        found
    }

    /// The file of the module called `name`, where one file alone is: of
    /// the project, or else of a package
    fn file_of_module(&self, name: &str) -> Option<&str> {
        match self.module_files().get(name).map(Vec::as_slice) {
            Some([uri]) => self.files.get_key_value(uri).map(|(uri, _)| uri.as_str()),
            None => self.packages.get(name).map(|package| package.uri.as_str()),
            _ => None,
        }
    }

    /// The files of each module of the project, by its name, read from the
    /// texts of all of them the first time a question looks for a module,
    /// until a file changes. A file that imports many modules looks for each
    /// of them.
    fn module_files(&self) -> Arc<ModuleFiles> {
        let mut kept = lock(&self.modules);
        kept.get_or_insert_with(|| {
            let mut index = ModuleFiles::new();
            for (uri, file) in &self.files {
                index
                    .entry(self.get_module_name(uri, &file.source))
                    .or_default()
                    .push(uri.clone());
            }
            Arc::new(index)
        })
        .clone()
    }

    /// The file and the declaration of the type called `name` of that kind
    /// in `module`. Where `module` is not known, of the one module that
    /// declares such a type.
    fn declared_in(&self, module: &str, name: &str, kind: TypeKind) -> Option<(&str, Node<'_>)> {
        let declarers = self.declarers(kind, name);
        let uri = match declarers.as_slice() {
            [(_, only)] if module.is_empty() => Some(only),
            _ => declarers
                .iter()
                .find(|(declaring, _)| declaring == module)
                .map(|(_, uri)| uri),
        };
        let Some(uri) = uri else {
            // A module of a package, which no module of the project replaces
            let package = self.packages.get(module)?;
            return Some((
                package.uri.as_str(),
                package.file()?.type_declaration(kind, name)?,
            ));
        };
        let (uri, file) = self.files.get_key_value(uri)?;
        Some((uri.as_str(), file.type_declaration(kind, name)?))
    }

    /// Get the type of an expression at a given node
    pub fn get_type(&self, uri: &str, node_id: usize) -> Option<Type> {
        self.files
            .get(uri)
            .and_then(|file| file.inference(uri))
            .and_then(|result| result.expression_types.get(&node_id).cloned())
    }

    /// Find the definition of a field at a given position
    pub fn find_field_definition(
        &self,
        uri: &str,
        node: Node,
        source: &str,
    ) -> Option<FieldDefinition> {
        self.find_field_definition_impl(uri, node, source, None)
    }

    /// Find the definition of a field at a given position, with target type alias for filtering
    /// When target is provided, structural matching will only return matches for that type alias
    pub fn find_field_definition_with_target(
        &self,
        uri: &str,
        node: Node,
        source: &str,
        target: &TargetTypeAlias,
    ) -> Option<FieldDefinition> {
        self.find_field_definition_impl(uri, node, source, Some(target))
    }

    fn find_field_definition_impl(
        &self,
        uri: &str,
        node: Node,
        source: &str,
        target_alias: Option<&TargetTypeAlias>,
    ) -> Option<FieldDefinition> {
        let node_kind = node.kind();
        let parent_kind = node.parent().map(|p| p.kind());

        // Check if this is a field reference
        let field_name = match (node_kind, parent_kind) {
            // Field in type definition
            ("lower_case_identifier", Some("field_type")) => {
                Some(node.utf8_text(source.as_bytes()).ok()?.to_string())
            }
            // Field access: user.name
            ("lower_case_identifier", Some("field_access_expr")) => {
                Some(node.utf8_text(source.as_bytes()).ok()?.to_string())
            }
            // Field accessor: .name
            ("lower_case_identifier", Some("field_accessor_function_expr")) => {
                Some(node.utf8_text(source.as_bytes()).ok()?.to_string())
            }
            // Field in record expression: { name = value }
            ("lower_case_identifier", Some("field")) => {
                // Check if this is the field name (first child, not the value)
                let parent = node.parent()?;
                let first_child = parent.child(0)?;
                if first_child.id() == node.id() && first_child.kind() == "lower_case_identifier" {
                    Some(node.utf8_text(source.as_bytes()).ok()?.to_string())
                } else {
                    None
                }
            }
            // Field in record pattern: { name }
            ("lower_pattern", Some("record_pattern")) => {
                Some(node.utf8_text(source.as_bytes()).ok()?.to_string())
            }
            // Fallback: walk up the tree to find if this is inside a field_type
            ("lower_case_identifier", _) => {
                // Check if any ancestor is a field_type
                let mut current = node.parent();
                while let Some(ancestor) = current {
                    if ancestor.kind() == "field_type" {
                        // Found it - this is a field in a type definition
                        // But we need to verify we're the field name, not a type reference
                        if let Some(first_child) = ancestor.child(0) {
                            // The field name should be the first child of field_type
                            if first_child.kind() == "lower_case_identifier" {
                                // Check if node is this first child or a descendant of it
                                if Self::is_same_or_ancestor(first_child, node) {
                                    return Some(
                                        node.utf8_text(source.as_bytes()).ok()?.to_string(),
                                    )
                                    .and_then(|name| {
                                        self.resolve_field_to_definition_impl(
                                            uri,
                                            &name,
                                            node,
                                            source,
                                            target_alias,
                                        )
                                    });
                                }
                            }
                        }
                        break;
                    }
                    current = ancestor.parent();
                }
                None
            }
            _ => None,
        }?;

        // Try to resolve to the field's type alias definition
        self.resolve_field_to_definition_impl(uri, &field_name, node, source, target_alias)
    }

    fn resolve_field_to_definition_impl(
        &self,
        uri: &str,
        field_name: &str,
        node: Node,
        source: &str,
        target_alias: Option<&TargetTypeAlias>,
    ) -> Option<FieldDefinition> {
        let parent = node.parent()?;

        match parent.kind() {
            "field_type" => {
                // This is the definition itself
                // Find the enclosing type alias
                let Some(type_alias) = self.find_enclosing_type_alias(parent) else {
                    // A field of an extensible record that an annotation writes
                    let record = parent.parent()?;
                    let mut cursor = record.walk();
                    let children: Vec<Node> = record.children(&mut cursor).collect();
                    if !children
                        .iter()
                        .any(|c| c.kind() == "record_base_identifier")
                    {
                        return None;
                    }
                    let fields: Vec<String> = children
                        .iter()
                        .filter(|c| c.kind() == "field_type")
                        .filter_map(|c| c.child_by_field_name("name"))
                        .map(|name| source[name.byte_range()].to_string())
                        .collect();
                    // Where several aliases fit, the one that the uses of the
                    // function give the parameter
                    return self.field_of_extensible(&fields, field_name).or_else(|| {
                        let ty = self.type_of_annotated_parameter(uri, record, source)?;
                        self.field_definition_from_type_impl(&ty, field_name, uri, target_alias)
                    });
                };
                let alias_name = self.get_type_alias_name(&type_alias, source)?;
                let module_name = self.get_module_name(uri, source);

                // If target is specified, only return if this field belongs to the target type alias
                if let Some(target) = target_alias {
                    if alias_name != target.name || module_name != target.module {
                        return None;
                    }
                }

                Some(FieldDefinition {
                    name: field_name.to_string(),
                    node_id: node.id(),
                    type_alias_name: Some(alias_name.clone()),
                    type_alias_node_id: Some(type_alias.id()),
                    module_name,
                    uri: uri.to_string(),
                })
            }
            "field_access_expr" => {
                // Get the target's type
                let target = parent.child_by_field_name("target")?;
                if let Some(decided) = self
                    .type_of_expression(uri, target, source)
                    .and_then(|ty| self.field_of_type(uri, &ty, field_name))
                {
                    return decided;
                }
                let target_text = target.utf8_text(source.as_bytes()).unwrap_or("?");
                let target_type = self.infer_type_of_node(uri, target, source);

                if let Some(target_type) = target_type {
                    let result = self.field_definition_from_type_impl(
                        &target_type,
                        field_name,
                        uri,
                        target_alias,
                    );

                    // If type-based resolution failed and target is a simple variable,
                    // try to collect all field accesses on that variable in the scope
                    if result.is_none() && target.kind() == "value_expr" {
                        if let Some(scope) = self.find_enclosing_scope(parent) {
                            let all_fields =
                                self.collect_field_accesses_on_variable(target_text, scope, source);
                            // If we found at least 2 fields, use structural matching
                            if all_fields.len() >= 2 {
                                // For structural matching, find the ACTUAL type first (without target filter)
                                // then verify it matches the target
                                let result =
                                    self.find_type_alias_by_fields(&all_fields, field_name, false);
                                if let Some(def) =
                                    Self::filter_by_target_alias(result, target_alias)
                                {
                                    return Some(def);
                                }
                            }
                        }
                    }

                    result
                } else {
                    None
                }
            }
            "field" => {
                // Record expression - try to find the record type
                let record_expr = match parent.parent() {
                    Some(r) => r,
                    None => {
                        return None;
                    }
                };
                tracing::debug!(
                    "find_field_definition(field): record_expr kind = {:?}",
                    record_expr.kind()
                );
                if record_expr.kind() == "record_expr" {
                    // Check if there's a base record (record update syntax like { a | name = ... })
                    let base_opt = record_expr
                        .children(&mut record_expr.walk())
                        .find(|c| c.kind() == "record_base_identifier");
                    if let Some(base) = base_opt {
                        if let Some(decided) = self
                            .type_of_expression(uri, base, source)
                            .and_then(|ty| self.field_of_type(uri, &ty, field_name))
                        {
                            return decided;
                        }
                        let base_text = base.utf8_text(source.as_bytes()).unwrap_or("?");
                        let base_type = self.infer_type_of_node(uri, base, source);
                        tracing::debug!(
                            "find_field_definition(field): base type = {:?}",
                            base_type
                        );
                        if let Some(ref base_type) = base_type {
                            let result = self.field_definition_from_type_impl(
                                base_type,
                                field_name,
                                uri,
                                target_alias,
                            );
                            if result.is_some() {
                                return result;
                            }
                        }

                        // If type-based resolution failed, try scope-based field collection
                        // (similar to field_access_expr case)
                        if let Some(scope) = self.find_enclosing_scope(parent) {
                            let all_fields =
                                self.collect_field_accesses_on_variable(base_text, scope, source);
                            // Also collect fields from the record update itself
                            let record_fields =
                                self.collect_record_expr_fields(record_expr, source);
                            let mut combined_fields = all_fields;
                            for f in record_fields {
                                if !combined_fields.contains(&f) {
                                    combined_fields.push(f);
                                }
                            }

                            // Two fields at least, which one alias alone has
                            if combined_fields.len() >= 2 {
                                let result = self.find_type_alias_by_fields(
                                    &combined_fields,
                                    field_name,
                                    false,
                                );
                                if let Some(def) =
                                    Self::filter_by_target_alias(result, target_alias)
                                {
                                    return Some(def);
                                }
                            }
                        }
                    }

                    // A record written out with exactly the fields of one alias
                    // is that alias's, and otherwise what its place asks for
                    if base_opt.is_none() {
                        let record_fields = self.collect_record_expr_fields(record_expr, source);
                        if record_fields.len() >= 2 {
                            if let Some(alias) =
                                self.find_type_alias_by_fields(&record_fields, field_name, true)
                            {
                                return Self::filter_by_target_alias(Some(alias), target_alias);
                            }
                        }
                        if let Some(decided) = self
                            .expected_type(uri, record_expr, source)
                            .and_then(|ty| self.field_of_type(uri, &ty, field_name))
                        {
                            return decided;
                        }
                    }

                    // What the inference worked out of the record
                    return self.get_type(uri, record_expr.id()).and_then(|ty| {
                        self.field_definition_from_type_impl(&ty, field_name, uri, target_alias)
                    });
                }
                None
            }
            "record_pattern" => {
                if let Some(decided) = self
                    .type_of_pattern(uri, parent, source)
                    .and_then(|ty| self.field_of_type(uri, &ty, field_name))
                {
                    return decided;
                }
                // Try to get the type being matched
                let pattern_type = self.get_type(uri, parent.id());
                if let Some(ref pattern_type) = pattern_type {
                    let def = self.field_definition_from_type_impl(
                        pattern_type,
                        field_name,
                        uri,
                        target_alias,
                    );
                    if let Some(def) = def {
                        return Some(def);
                    }
                }

                // Fallback: collect fields from the record pattern and use structural matching
                let record_fields = self.collect_pattern_fields(parent, source);
                // Require at least 2 fields to avoid false positives
                if record_fields.len() >= 2 {
                    // For structural matching, find the ACTUAL type first (without target filter)
                    let result = self.find_type_alias_by_fields(&record_fields, field_name, false);
                    if let Some(def) = Self::filter_by_target_alias(result, target_alias) {
                        return Some(def);
                    }
                }
                None
            }
            // An accessor, `.width`, takes any record with the field: the
            // record that its place asks for it to take tells which
            "field_accessor_function_expr" => {
                let asked = self.expected_type(uri, parent, source)?;
                let record = unfold_first_param(&asked)?;
                self.field_of_type(uri, &record, field_name).flatten()
            }
            _ => None,
        }
    }

    /// Find the enclosing type alias or custom type declaration
    /// Returns the type_alias_declaration or type_declaration node
    fn find_enclosing_type_alias<'a>(&self, node: Node<'a>) -> Option<Node<'a>> {
        let mut current = Some(node);
        while let Some(n) = current {
            if n.kind() == "type_alias_declaration" || n.kind() == "type_declaration" {
                return Some(n);
            }
            current = n.parent();
        }
        None
    }

    /// Check if `ancestor` is the same node as `node` or an ancestor of it
    fn is_same_or_ancestor(ancestor: Node, node: Node) -> bool {
        if ancestor.id() == node.id() {
            return true;
        }
        let mut current = node.parent();
        while let Some(n) = current {
            if n.id() == ancestor.id() {
                return true;
            }
            current = n.parent();
        }
        false
    }

    /// Get the name of a type alias
    fn get_type_alias_name(&self, type_alias: &Node, source: &str) -> Option<String> {
        type_alias
            .child_by_field_name("name")
            .and_then(|n| n.utf8_text(source.as_bytes()).ok())
            .map(|s| s.to_string())
    }

    /// Get module name from the file
    fn get_module_name(&self, uri: &str, source: &str) -> String {
        // The text tells it without a parse, for each file that a lookup of
        // a module goes through
        if let Some(name) = module_header::module_name_in_text(source) {
            return name.to_string();
        }
        if let Some(name) = self
            .get_tree(uri)
            .and_then(|tree| module_header::module_name(tree, source))
        {
            return name;
        }

        // Fall back to deriving from path
        Path::new(uri)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown")
            .to_string()
    }

    /// Infer the type of a specific node
    fn infer_type_of_node(&self, uri: &str, node: Node, source: &str) -> Option<Type> {
        tracing::info!(
            "infer_type_of_node: node kind={}, id={}",
            node.kind(),
            node.id()
        );

        // First check cache
        if let Some(ty) = self.get_type(uri, node.id()) {
            tracing::info!("infer_type_of_node: cache hit {:?}", ty);
            return Some(ty);
        }

        // Otherwise do local inference
        let file = self.files.get(uri)?;
        let mut scope = InferenceScope::new(
            source,
            uri.to_string(),
            file.symbol_links()?,
            file.type_modules()?,
        );

        // Find the containing value_declaration to establish parameter bindings
        // This is needed for field access like user.name where user is a function parameter
        if let Some(containing_decl) = Self::find_containing_value_declaration(node) {
            tracing::info!("infer_type_of_node: found containing decl, running inference");
            // Run inference on the whole declaration first to bind parameters
            scope.infer(containing_decl);
            // Now get the type of the specific node from the expression_types cache
            if let Some(ty) = scope.get_expr_type(node.id()) {
                tracing::info!("infer_type_of_node: got type from decl inference: {:?}", ty);
                return Some(ty);
            }
            tracing::info!(
                "infer_type_of_node: node {} not in expression_types after decl inference",
                node.id()
            );
        }

        let ty = scope.infer(node);
        tracing::info!("infer_type_of_node: direct infer result: {:?}", ty);
        Some(ty)
    }

    /// Find the containing value_declaration for a node
    fn find_containing_value_declaration(node: Node) -> Option<Node> {
        let mut current = node.parent();
        while let Some(n) = current {
            if n.kind() == "value_declaration" {
                return Some(n);
            }
            current = n.parent();
        }
        None
    }

    /// Filter a field definition result by target alias.
    /// Returns Some if no target specified, or if the definition matches the target.
    fn filter_by_target_alias(
        def: Option<FieldDefinition>,
        target_alias: Option<&TargetTypeAlias>,
    ) -> Option<FieldDefinition> {
        let def = def?;
        if let Some(target) = target_alias {
            if !Self::matches_target_alias(&def, target) {
                return None;
            }
        }
        Some(def)
    }

    /// Check if a field definition matches a target type alias.
    fn matches_target_alias(def: &FieldDefinition, target: &TargetTypeAlias) -> bool {
        def.type_alias_name.as_deref() == Some(target.name.as_str())
            && def.module_name == target.module
    }

    /// The definition of the field `field_name` of a value of type `ty`, as
    /// the inference of the file at `uri` gives it
    fn field_definition_from_type_impl(
        &self,
        ty: &Type,
        field_name: &str,
        uri: &str,
        target: Option<&TargetTypeAlias>,
    ) -> Option<FieldDefinition> {
        match ty {
            // A record that an alias names
            Type::Record(record) if record.fields.contains_key(field_name) => {
                let alias = record.alias.as_ref()?;
                let module =
                    self.module_of_type(uri, &alias.module, &alias.name, TypeKind::Alias)?;
                self.find_field_in_type_alias(&module, &alias.name, field_name)
            }
            // A record that only its uses tell, where they use two fields at
            // least: the one alias that has them all
            Type::MutableRecord(record)
                if record.fields.contains_key(field_name) && record.fields.len() >= 2 =>
            {
                let fields: Vec<String> = record.fields.keys().cloned().collect();
                Self::filter_by_target_alias(
                    self.find_type_alias_by_fields(&fields, field_name, false),
                    target,
                )
            }
            // An alias, which the inference keeps under its name
            Type::Union(named) => {
                let module =
                    self.module_of_type(uri, &named.module, &named.name, TypeKind::Alias)?;
                self.find_field_in_type_alias(&module, &named.name, field_name)
            }
            _ => None,
        }
    }

    /// The module that declares the type `name` of that kind named in the
    /// file at `uri`, where inference worked out `module` from that file
    /// alone. When it could not, as for a type that came through `exposing
    /// (..)`: the one module that declares such a type, or else the one of
    /// those that the file imports with `exposing (..)`. None where that
    /// leaves more than one, rather than whichever comes first.
    fn module_of_type(
        &self,
        uri: &str,
        module: &str,
        name: &str,
        kind: TypeKind,
    ) -> Option<String> {
        if !module.is_empty() {
            return Some(module.to_string());
        }
        let declaring: Vec<String> = self
            .declarers(kind, name)
            .into_iter()
            .map(|(module, _)| module)
            .collect();
        if let [only] = declaring.as_slice() {
            return Some(only.clone());
        }
        let file = self.file(uri)?;
        let mut through_all = file
            .type_modules()?
            .imports()
            .iter()
            .filter(|import| matches!(import.exposing, ExposingInfo::All))
            .filter(|import| declaring.contains(&import.module_name));
        match (through_all.next(), through_all.next()) {
            (Some(import), None) => Some(import.module_name.clone()),
            _ => None,
        }
    }

    /// The field `field_name` of the type alias `type_name` of `module`
    fn find_field_in_type_alias(
        &self,
        module: &str,
        type_name: &str,
        field_name: &str,
    ) -> Option<FieldDefinition> {
        let (uri, declaration) = self.declared_in(module, type_name, TypeKind::Alias)?;
        self.find_field_in_record_type(
            declaration.child_by_field_name("typeExpression")?,
            field_name,
            uri,
            &self.file(uri)?.source,
            type_name,
            declaration.id(),
        )
    }

    /// Find a field in a record type expression
    fn find_field_in_record_type(
        &self,
        node: Node,
        field_name: &str,
        uri: &str,
        source: &str,
        type_alias_name: &str,
        type_alias_node_id: usize,
    ) -> Option<FieldDefinition> {
        if node.kind() == "record_type" {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "field_type" {
                    if let Some(name_node) = child.child_by_field_name("name") {
                        let name = name_node.utf8_text(source.as_bytes()).ok()?;
                        if name == field_name {
                            return Some(FieldDefinition {
                                name: field_name.to_string(),
                                node_id: name_node.id(),
                                type_alias_name: Some(type_alias_name.to_string()),
                                type_alias_node_id: Some(type_alias_node_id),
                                module_name: self.get_module_name(uri, source),
                                uri: uri.to_string(),
                            });
                        }
                    }
                }
            }
        }
        // Recurse into children
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if let Some(def) = self.find_field_in_record_type(
                child,
                field_name,
                uri,
                source,
                type_alias_name,
                type_alias_node_id,
            ) {
                return Some(def);
            }
        }
        None
    }

    /// Find all field accesses on the same variable within a scope
    /// Returns a set of field names accessed on the given variable
    fn collect_field_accesses_on_variable(
        &self,
        variable_name: &str,
        scope: Node,
        source: &str,
    ) -> Vec<String> {
        let mut fields = Vec::new();
        self.collect_field_accesses_recursive(variable_name, scope, source, &mut fields);
        fields
    }

    fn collect_field_accesses_recursive(
        &self,
        variable_name: &str,
        node: Node,
        source: &str,
        fields: &mut Vec<String>,
    ) {
        // Check for field_access_expr (like `user.name`)
        if node.kind() == "field_access_expr" {
            if let Some(target) = node.child_by_field_name("target") {
                let target_text = target.utf8_text(source.as_bytes()).unwrap_or("?");
                // Check if target text matches the variable name we're looking for
                if target_text == variable_name {
                    // Get the field - it's the last child (lower_case_identifier after the dot)
                    let mut cursor = node.walk();
                    let last_child = node.children(&mut cursor).last();
                    if let Some(field_node) = last_child {
                        if field_node.kind() == "lower_case_identifier" {
                            if let Ok(field_name) = field_node.utf8_text(source.as_bytes()) {
                                if !fields.contains(&field_name.to_string()) {
                                    fields.push(field_name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }

        // Check for record_expr with base identifier (like `{ a | name = ... }`)
        if node.kind() == "record_expr" {
            let mut cursor = node.walk();
            let has_matching_base = node.children(&mut cursor).any(|c| {
                c.kind() == "record_base_identifier"
                    && c.utf8_text(source.as_bytes()).unwrap_or("?") == variable_name
            });
            if has_matching_base {
                // Collect all field names from this record update
                let record_fields = self.collect_record_expr_fields(node, source);
                for f in record_fields {
                    if !fields.contains(&f) {
                        fields.push(f);
                    }
                }
            }
        }

        // Recurse into children
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.collect_field_accesses_recursive(variable_name, child, source, fields);
        }
    }

    /// Find the enclosing scope for a node (lambda body, let binding, or function body)
    fn find_enclosing_scope<'a>(&self, node: Node<'a>) -> Option<Node<'a>> {
        let mut current = node.parent();
        while let Some(n) = current {
            match n.kind() {
                "anonymous_function_expr" | "let_in_expr" | "value_declaration" => {
                    return Some(n);
                }
                _ => {}
            }
            current = n.parent();
        }
        None
    }

    /// Check if a node is a field definition (in a type alias)
    pub fn is_field_definition(&self, node: Node) -> bool {
        node.parent()
            .map(|p| p.kind() == "field_type")
            .unwrap_or(false)
    }

    /// Get all files that have been indexed
    pub fn indexed_files(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(|s| s.as_str())
    }

    /// Get the cached tree for a file
    pub fn get_tree(&self, uri: &str) -> Option<&Tree> {
        self.file(uri).and_then(IndexedFile::tree)
    }

    /// The bindings of a file, by the node that holds them, built once from
    /// its cached tree
    pub fn get_symbol_links(&self, uri: &str) -> Option<&SymbolLinks> {
        self.file(uri).and_then(IndexedFile::symbol_links)
    }

    /// Get the cached source for a file
    pub fn get_source(&self, uri: &str) -> Option<&str> {
        self.file(uri).map(|file| file.source.as_str())
    }

    /// Clear cached data for a file
    pub fn invalidate_file(&mut self, uri: &str) {
        self.files.remove(uri);
        self.forget_declarers();
    }

    /// Get all field usages for a given field name
    pub fn find_all_field_usages(&self, uri: &str, field_name: &str) -> Vec<(String, usize)> {
        let mut usages = Vec::new();

        if let Some(result) = self.files.get(uri).and_then(|file| file.inference(uri)) {
            for ref_info in result.field_references.get(field_name) {
                usages.push((ref_info.uri.clone(), ref_info.node_id));
            }
        }

        usages
    }

    /// Collect field names from a record expression
    fn collect_record_expr_fields(&self, record_expr: Node, source: &str) -> Vec<String> {
        let mut fields = Vec::new();
        let mut cursor = record_expr.walk();
        for child in record_expr.children(&mut cursor) {
            if child.kind() == "field" {
                // The field name is the first lower_case_identifier child
                if let Some(first_child) = child.child(0) {
                    if first_child.kind() == "lower_case_identifier" {
                        if let Ok(name) = first_child.utf8_text(source.as_bytes()) {
                            fields.push(name.to_string());
                        }
                    }
                }
            }
        }
        fields
    }

    /// Collect field names from a record pattern like { email, pressedSubmitEmail, emailSent }
    fn collect_pattern_fields(&self, record_pattern: Node, source: &str) -> Vec<String> {
        let mut fields = Vec::new();
        let mut cursor = record_pattern.walk();
        for child in record_pattern.children(&mut cursor) {
            // Record patterns have lower_pattern children for each field
            if child.kind() == "lower_pattern" {
                if let Ok(name) = child.utf8_text(source.as_bytes()) {
                    fields.push(name.to_string());
                }
            }
        }
        fields
    }

    /// Find a record_type node within a union variant
    fn find_record_in_union_variant<'a>(&self, variant: Node<'a>) -> Option<Node<'a>> {
        let mut cursor = variant.walk();
        for child in variant.children(&mut cursor) {
            // Record type might be directly in the variant
            if child.kind() == "record_type" {
                return Some(child);
            }
            // Or might be wrapped in a type reference
            if child.kind() == "type_ref" || child.kind() == "type_expression" {
                if let Some(record) = self.find_record_type_node(child) {
                    return Some(record);
                }
            }
        }
        None
    }
    /// Find a record_type node within a type expression
    fn find_record_type_node<'a>(&self, node: Node<'a>) -> Option<Node<'a>> {
        if node.kind() == "record_type" {
            return Some(node);
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if let Some(found) = self.find_record_type_node(child) {
                return Some(found);
            }
        }
        None
    }
}

impl Default for TypeChecker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_elm::LANGUAGE.into())
            .unwrap();
        parser.parse(source, None).unwrap()
    }

    #[test]
    fn test_an_alias_without_its_module_is_told_by_the_imports_or_not_at_all() {
        let mut checker = TypeChecker::new();
        let page = |name: &str| {
            format!("module {name} exposing (..)\n\ntype alias Model =\n    {{ title : String }}\n")
        };
        checker.index_file("file:///A.elm", &page("A"));
        checker.index_file("file:///B.elm", &page("B"));
        checker.index_file(
            "file:///Only.elm",
            "module Only exposing (..)\n\ntype alias Single =\n    { title : String }\n",
        );
        checker.index_file(
            "file:///OneOfThem.elm",
            "module OneOfThem exposing (..)\n\nimport A exposing (..)\nimport B\n",
        );
        checker.index_file(
            "file:///Both.elm",
            "module Both exposing (..)\n\nimport A exposing (..)\nimport B exposing (..)\n",
        );

        let module_of =
            |uri: &str, name: &str| checker.module_of_type(uri, "", name, TypeKind::Alias);
        assert_eq!(
            module_of("file:///OneOfThem.elm", "Model").as_deref(),
            Some("A")
        );
        assert_eq!(module_of("file:///Both.elm", "Model"), None);
        assert_eq!(
            module_of("file:///Both.elm", "Single").as_deref(),
            Some("Only")
        );
        assert_eq!(module_of("file:///Both.elm", "Missing"), None);
        // What inference worked out stands
        assert_eq!(
            checker
                .module_of_type("file:///Both.elm", "B", "Model", TypeKind::Alias)
                .as_deref(),
            Some("B")
        );
    }

    #[test]
    fn test_a_file_may_declare_the_words_after_type_and_after_equals_or_bar() {
        let names = DeclarableNames::of(
            "module Shapes exposing (..)\n\n\ntype alias Size =\n    { width : Float }\n\n\ntype Shape\n    = Square Size\n    | Dot\n\n\narea : Size -> Float\narea size =\n    size.width\n",
        );
        assert!(names.may_declare_type(TypeKind::Alias, "Size"));
        assert!(!names.may_declare_type(TypeKind::Alias, "Shape"));
        assert!(names.may_declare_type(TypeKind::Custom, "Shape"));
        assert!(names.variants.contains("Square") && names.variants.contains("Dot"));
        assert!(!names.variants.contains("Size"), "an argument of a variant");
        assert!(!names.variants.contains("Squ"), "a part of a word");
    }

    #[test]
    fn test_a_file_is_parsed_only_when_its_text_may_declare_the_alias() {
        let file = IndexedFile::new("module M exposing (..)\n\ntype alias ModelPart =\n    { a : Int }\n\n-- type alias Model\n");
        let declares =
            |file: &IndexedFile, name: &str| file.type_declaration(TypeKind::Alias, name).is_some();
        assert!(!declares(&file, "Mod"));
        assert!(!declares(&file, "Model"), "a comment declares nothing");
        assert!(declares(&file, "ModelPart"));
        let unrelated = IndexedFile::new("module N exposing (..)\n\nx = 1\n");
        assert!(!declares(&unrelated, "Model"));
        assert!(
            unrelated.tree.get().is_none(),
            "a file that cannot declare it is not parsed"
        );
    }

    #[test]
    fn test_find_field_definition_in_type_alias() {
        let source = r#"
module Test exposing (..)

type alias User =
    { name : String
    , email : String
    }
"#;
        let mut checker = TypeChecker::new();
        checker.index_file("test.elm", source);

        // Find the "name" field node in the tree the checker works with
        let root = checker
            .get_tree("test.elm")
            .expect("Could not parse")
            .root_node();
        let field = find_field_node(root, source, "name").expect("Could not find name field");
        let def = checker.find_field_definition("test.elm", field, source);
        assert!(def.is_some());
        let def = def.unwrap();
        assert_eq!(def.name, "name");
        assert_eq!(def.type_alias_name, Some("User".to_string()));
    }

    fn find_field_node<'a>(node: Node<'a>, source: &str, field_name: &str) -> Option<Node<'a>> {
        if node.kind() == "lower_case_identifier" {
            if let Ok(text) = node.utf8_text(source.as_bytes()) {
                if text == field_name && node.parent().map(|p| p.kind()) == Some("field_type") {
                    return Some(node);
                }
            }
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if let Some(found) = find_field_node(child, source, field_name) {
                return Some(found);
            }
        }
        None
    }

    fn find_node_at_point(node: Node, point: tree_sitter::Point) -> Option<Node> {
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

        if !point_in_range(point, node.start_position(), node.end_position()) {
            return None;
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if let Some(found) = find_node_at_point(child, point) {
                return Some(found);
            }
        }

        Some(node)
    }

    #[test]
    fn test_find_node_at_field_position() {
        let source = r#"module FieldRename exposing (..)


type alias Person =
    { name : String
    , email : String
    }
"#;
        let tree = parse(source);

        // Line 4 (0-indexed), character 6 - should be 'n' of 'name'
        let point = tree_sitter::Point::new(4, 6);

        let node = find_node_at_point(tree.root_node(), point).expect("Should find node");

        println!("Found node kind: {}", node.kind());
        println!("Found node text: {:?}", node.utf8_text(source.as_bytes()));
        println!(
            "Found node position: {:?} - {:?}",
            node.start_position(),
            node.end_position()
        );
        if let Some(parent) = node.parent() {
            println!("Parent kind: {}", parent.kind());
        }

        assert_eq!(
            node.kind(),
            "lower_case_identifier",
            "Expected lower_case_identifier"
        );
        assert_eq!(
            node.utf8_text(source.as_bytes()).unwrap(),
            "name",
            "Expected 'name'"
        );
        assert_eq!(
            node.parent().map(|p| p.kind()),
            Some("field_type"),
            "Parent should be field_type"
        );
    }
}
