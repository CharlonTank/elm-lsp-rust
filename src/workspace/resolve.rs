//! Name resolution for the renames.
//!
//! A name in Elm source is resolved the way the compiler resolves it: a
//! qualified name through the import whose module name or alias is its
//! qualifier, an unqualified one through the local bindings around it, then
//! the declarations of its own module, then the imports that expose it.
//! Values, types and constructors are three namespaces, so `Lookup` the type
//! and `Lookup` the variant are different names. Matching a use by its text
//! alone would catch every namesake, which is why the renames go through here.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use lsp_types::*;
use tree_sitter::Tree;

use crate::failure::{Failure, Outcome};
use super::declarations::{lines_of_types, Parts};
use super::defaults::{core_variants, default_home, is_default_import, DEFAULT_IMPORTS};
use super::names::Names;
use super::{is_evergreen, ElmModule, ExposingInfo, ImportInfo, Workspace};
use crate::symbol::{ElmSymbol, SymbolKind};
use crate::field_inference::{bound_names, collect_pattern_names, text};
use crate::parallel::in_parallel;
use crate::parser::{child_of_kind, is_closed_record_alias, range_of, to_point, LONG_SOURCE};

/// The kind of thing a name names. Each kind has names of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Namespace {
    /// Functions, constants and ports
    Value,
    /// Custom types and type aliases
    Type,
    /// Variants, and the constructor of a record type alias
    Constructor,
}

impl Namespace {
    /// The namespace of what a top-level declaration of this name declares
    pub(super) fn of_declaration(name: &str) -> Self {
        match name.starts_with(char::is_uppercase) {
            true => Namespace::Type,
            false => Namespace::Value,
        }
    }
}

/// A top-level declaration of a module, which a rename starts from.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    pub module: &'a str,
    pub name: &'a str,
    pub namespace: Namespace,
}

/// The top-level names a module declares.
#[derive(Debug, Default)]
pub(super) struct Declared {
    values: HashSet<String>,
    types: HashSet<String>,
    constructors: HashSet<String>,
    /// The constructors each type brings along: the variants of a custom
    /// type, and the alias itself for a record type alias
    constructors_of: HashMap<String, Vec<String>>,
    /// The record type aliases. Listed in an exposing list without `(..)`,
    /// one lets its constructor out, and a custom type does not.
    record_aliases: HashSet<String>,
}

impl Declared {
    /// Build `Declared` directly from the indexed top-level symbols of an `ElmModule`,
    /// without parsing a tree-sitter AST.
    pub(super) fn from_module(module: &ElmModule) -> Self {
        Self::from_symbols(&module.symbols)
    }

    pub(super) fn from_symbols(symbols: &[ElmSymbol]) -> Self {
        let mut declared = Declared::default();
        for sym in symbols {
            match sym.kind {
                SymbolKind::Function => {
                    if sym.is_top_level {
                        declared.values.insert(sym.name.clone());
                    }
                }
                SymbolKind::Port => {
                    declared.values.insert(sym.name.clone());
                }
                SymbolKind::Type => {
                    let variants: Vec<String> =
                        sym.variants.iter().map(|v| v.name.clone()).collect();
                    declared.constructors.extend(variants.iter().cloned());
                    declared.constructors_of.insert(sym.name.clone(), variants);
                    declared.types.insert(sym.name.clone());
                }
                SymbolKind::Alias => {
                    if sym.is_record_alias {
                        declared.record_aliases.insert(sym.name.clone());
                        declared.constructors.insert(sym.name.clone());
                        declared
                            .constructors_of
                            .insert(sym.name.clone(), vec![sym.name.clone()]);
                    }
                    declared.types.insert(sym.name.clone());
                }
            }
        }
        declared
    }

    pub(super) fn of(root: tree_sitter::Node, source: &str) -> Self {
        let mut declared = Declared::default();
        let mut cursor = root.walk();
        for node in root.children(&mut cursor) {
            match node.kind() {
                "value_declaration" => {
                    let name = node
                        .child_by_field_name("functionDeclarationLeft")
                        .and_then(|left| left.child(0));
                    if let Some(name) = name {
                        declared.values.insert(text(name, source).to_string());
                    }
                }
                "port_annotation" => {
                    if let Some(name) = node.child_by_field_name("name") {
                        declared.values.insert(text(name, source).to_string());
                    }
                }
                "type_declaration" => {
                    let Some(name) = node.child_by_field_name("name") else {
                        continue;
                    };
                    let name = text(name, source).to_string();
                    let variants = variant_names(node, source);
                    declared.constructors.extend(variants.iter().cloned());
                    declared.constructors_of.insert(name.clone(), variants);
                    declared.types.insert(name);
                }
                "type_alias_declaration" => {
                    let Some(name) = node.child_by_field_name("name") else {
                        continue;
                    };
                    let name = text(name, source).to_string();
                    if is_closed_record_alias(node) {
                        declared.record_aliases.insert(name.clone());
                        declared.constructors.insert(name.clone());
                        declared
                            .constructors_of
                            .insert(name.clone(), vec![name.clone()]);
                    }
                    declared.types.insert(name);
                }
                _ => {}
            }
        }
        declared
    }

    /// All the variants of the custom type that has this variant
    pub(super) fn variants_alongside(&self, variant: &str) -> Option<&Vec<String>> {
        self.constructors_of
            .iter()
            .find(|(type_name, constructors)| {
                !self.record_aliases.contains(*type_name)
                    && constructors
                        .iter()
                        .any(|constructor| constructor == variant)
            })
            .map(|(_, constructors)| constructors)
    }

    /// The entry of an exposing list that brings a name of this module along
    pub(super) fn entry_for(&self, namespace: Namespace, name: &str) -> String {
        let has_it = |constructors: &Vec<String>| constructors.iter().any(|one| one == name);
        let mut types = self.constructors_of.iter();
        let of_constructor = types.find(|(_, constructors)| has_it(constructors));
        match of_constructor {
            Some((type_name, _))
                if namespace == Namespace::Constructor
                    && !self.record_aliases.contains(type_name) =>
            {
                format!("{type_name}(..)")
            }
            _ => name.to_string(),
        }
    }

    /// The names that a declaration of this module makes: its own and, for a type,
    /// those of its constructors
    pub(super) fn names_of<'s>(&'s self, name: &'s str) -> Vec<(Namespace, &'s str)> {
        let constructors = self.constructors_of.get(name).into_iter().flatten();
        let constructors = constructors.map(|one| (Namespace::Constructor, one.as_str()));
        let own = (Namespace::of_declaration(name), name);
        std::iter::once(own).chain(constructors).collect()
    }

    /// The names that an entry of an exposing list of this module brings
    pub(super) fn names_in<'s>(&'s self, entry: &'s str) -> Vec<(Namespace, &'s str)> {
        let opened = entry.strip_suffix("(..)");
        let alias = self.record_aliases.get(entry).map(String::as_str);
        match opened.or(alias) {
            Some(type_name) => self.names_of(type_name),
            None => vec![(Namespace::of_declaration(entry), entry)],
        }
    }

    /// The names of this module that another one does not declare in the same way
    pub(super) fn names_not_in<'s>(&'s self, other: &Self) -> Vec<&'s str> {
        let left_out = |ours: &'s HashSet<String>, theirs: &HashSet<String>| -> Vec<&'s str> {
            let gone = ours.iter().filter(|name| !theirs.contains(*name));
            gone.map(String::as_str).collect()
        };
        [
            left_out(&self.values, &other.values),
            left_out(&self.types, &other.types),
            left_out(&self.constructors, &other.constructors),
        ]
        .concat()
    }

    pub(super) fn has(&self, namespace: Namespace, name: &str) -> bool {
        match namespace {
            Namespace::Value => self.values.contains(name),
            Namespace::Type => self.types.contains(name),
            Namespace::Constructor => self.constructors.contains(name),
        }
    }
}

/// What the index of a module answers about one name. `Declared` is made for many.
impl ElmModule {
    /// Whether the module has the name at its top level
    pub(super) fn declares(&self, namespace: Namespace, name: &str) -> bool {
        let is_so_called = |symbol: &ElmSymbol| symbol.name == name;
        self.symbols
            .iter()
            .any(|symbol| match (namespace, symbol.kind) {
                (Namespace::Value, SymbolKind::Function) => {
                    symbol.is_top_level && is_so_called(symbol)
                }
                (Namespace::Value, SymbolKind::Port)
                | (Namespace::Type, SymbolKind::Type | SymbolKind::Alias) => is_so_called(symbol),
                (Namespace::Constructor, SymbolKind::Type) => symbol.has_variant(name),
                (Namespace::Constructor, SymbolKind::Alias) => {
                    symbol.is_record_alias && is_so_called(symbol)
                }
                _ => false,
            })
    }

    /// The variants of a custom type, or the constructor of a record alias
    pub(super) fn constructors_of(&self, type_name: &str) -> Vec<&str> {
        let is_so_called = |symbol: &&ElmSymbol| symbol.name == type_name;
        let types = self.symbols.iter().filter(is_so_called);
        types
            .flat_map(|symbol| match symbol.kind {
                SymbolKind::Type => symbol
                    .variants
                    .iter()
                    .map(|one| one.name.as_str())
                    .collect(),
                SymbolKind::Alias if symbol.is_record_alias => vec![symbol.name.as_str()],
                _ => Vec::new(),
            })
            .collect()
    }

    /// The custom type that has this variant
    pub(super) fn type_of_variant(&self, variant: &str) -> Option<&str> {
        let mut types = self.symbols.iter();
        let of_it = types.find(|symbol| symbol.has_variant(variant))?;
        Some(&of_it.name)
    }
}

/// The names of a custom type's variants
pub(super) fn variant_names(declaration: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut cursor = declaration.walk();
    declaration
        .children_by_field_name("unionVariant", &mut cursor)
        .filter_map(|variant| variant.child_by_field_name("name"))
        .map(|name| text(name, source).to_string())
        .collect()
}

/// Where a name stands, which decides how it resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Site<'s> {
    /// A use in an expression, a pattern or a type
    Use,
    /// The name that a top-level declaration declares
    Declaration,
    /// The name in the type annotation of a top-level declaration, or in the
    /// module's exposing list
    OwnModule,
    /// An entry in the exposing list of an import of this module
    ImportOf(&'s str),
}

/// One name in a module's source.
#[derive(Debug, Clone, Copy)]
pub(super) struct Occurrence<'s> {
    pub(super) namespace: Namespace,
    pub(super) qualifier: Option<&'s str>,
    pub(super) name: &'s str,
    /// The name alone, without its qualifier
    pub(super) range: Range,
    pub(super) site: Site<'s>,
}

/// A qualified or unqualified name: the qualifier, if any, and the last part.
pub(super) fn split_qid<'s>(
    qid: tree_sitter::Node<'s>,
    source: &'s str,
) -> Option<(Option<&'s str>, tree_sitter::Node<'s>)> {
    let last = qid.child(qid.child_count().checked_sub(1)?)?;
    let qualifier = (last.start_byte() > qid.start_byte())
        .then(|| source[qid.start_byte()..last.start_byte()].trim_end_matches('.'));
    Some((qualifier, last))
}

/// The first name below `node` that `wanted` accepts of those that are bound
/// locally: a parameter, a variable of a pattern, or a declaration in a `let`
pub(super) fn local_binding<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
    wanted: &dyn Fn(&str) -> bool,
) -> Option<tree_sitter::Node<'t>> {
    local_binding_below(
        node,
        node.parent().map(|parent| parent.kind()),
        source,
        wanted,
    )
}

/// `local_binding` for a node whose parent has the kind `parent`. Uses an
/// explicit stack so deeply nested syntax trees cannot overflow the call stack.
fn local_binding_below<'t>(
    root: tree_sitter::Node<'t>,
    root_parent: Option<&'t str>,
    source: &str,
    wanted: &dyn Fn(&str) -> bool,
) -> Option<tree_sitter::Node<'t>> {
    let mut stack: Vec<(tree_sitter::Node<'t>, Option<&'t str>)> = vec![(root, root_parent)];
    let mut children_buf = Vec::new();
    while let Some((node, parent)) = stack.pop() {
        let top_level = parent == Some("file");
        let bound = match node.kind() {
            "lower_pattern" => Some(node),
            "value_declaration" if !top_level => node
                .child_by_field_name("functionDeclarationLeft")
                .and_then(|left| left.child(0)),
            _ => None,
        };
        if let Some(name) = bound.filter(|name| wanted(text(*name, source))) {
            return Some(name);
        }
        let kind = node.kind();
        children_buf.clear();
        let mut cursor = node.walk();
        children_buf.extend(node.children(&mut cursor));
        for child in children_buf.drain(..).rev() {
            stack.push((child, Some(kind)));
        }
    }
    None
}

/// Visit every name of a module with the local bindings in force where it
/// stands. A local binding can only hide a value.
pub(super) fn walk<'s>(
    node: tree_sitter::Node<'s>,
    source: &'s str,
    bound: &mut Vec<&'s str>,
    visit: &mut dyn FnMut(Occurrence<'s>, &[&'s str]),
) {
    walk_below(
        node,
        node.parent().map(|parent| parent.kind()),
        source,
        bound,
        visit,
    );
}

/// `walk` for a node whose parent has the kind `parent`, using an explicit
/// stack with scope-restore frames so deeply nested expressions cannot
/// overflow the call stack.
fn walk_below<'s>(
    root: tree_sitter::Node<'s>,
    root_parent: Option<&'s str>,
    source: &'s str,
    bound: &mut Vec<&'s str>,
    visit: &mut dyn FnMut(Occurrence<'s>, &[&'s str]),
) {
    enum WalkStep<'s> {
        Visit(tree_sitter::Node<'s>, Option<&'s str>),
        Truncate(usize),
    }

    let mut emit =
        |namespace, qualifier, name_node: tree_sitter::Node<'s>, site, bound: &[&'s str]| {
            visit(
                Occurrence {
                    namespace,
                    qualifier,
                    name: text(name_node, source),
                    range: range_of(name_node),
                    site,
                },
                bound,
            )
        };

    let mut stack = vec![WalkStep::Visit(root, root_parent)];
    let mut children_buf = Vec::new();
    while let Some(step) = stack.pop() {
        let (node, parent) = match step {
            WalkStep::Truncate(depth) => {
                bound.truncate(depth);
                continue;
            }
            WalkStep::Visit(node, parent) => (node, parent),
        };
        let depth = bound.len();
        let top_level = parent == Some("file");

        match node.kind() {
            "value_expr" => {
                if let Some(qid) = node.child_by_field_name("name") {
                    let namespace = if qid.kind() == "value_qid" {
                        Namespace::Value
                    } else {
                        Namespace::Constructor
                    };
                    if let Some((qualifier, name)) = split_qid(qid, source) {
                        emit(namespace, qualifier, name, Site::Use, bound);
                    }
                }
                continue;
            }
            "record_base_identifier" => {
                // In a record type it is a type variable
                if parent == Some("record_expr") {
                    if let Some(name) = node.child(0) {
                        emit(Namespace::Value, None, name, Site::Use, bound);
                    }
                }
                continue;
            }
            "type_annotation" => {
                if let Some(name) = node.child_by_field_name("name") {
                    let site = if top_level {
                        Site::OwnModule
                    } else {
                        Site::Use
                    };
                    emit(Namespace::Value, None, name, site, bound);
                }
            }
            "type_ref" => {
                if let Some(qid) = node
                    .child(0)
                    .filter(|child| child.kind() == "upper_case_qid")
                {
                    if let Some((qualifier, name)) = split_qid(qid, source) {
                        emit(Namespace::Type, qualifier, name, Site::Use, bound);
                    }
                }
            }
            "union_pattern" | "nullary_constructor_argument_pattern" => {
                let qid = node.child_by_field_name("constructor").or_else(|| {
                    node.child(0)
                        .filter(|child| child.kind() == "upper_case_qid")
                });
                if let Some((qualifier, name)) = qid.and_then(|qid| split_qid(qid, source)) {
                    emit(Namespace::Constructor, qualifier, name, Site::Use, bound);
                }
            }
            "union_variant" => {
                if let Some(name) = node.child_by_field_name("name") {
                    emit(Namespace::Constructor, None, name, Site::Declaration, bound);
                }
            }
            "type_declaration" | "type_alias_declaration" => {
                if let Some(name) = node.child_by_field_name("name") {
                    emit(Namespace::Type, None, name, Site::Declaration, bound);
                    if node.kind() == "type_alias_declaration" && is_closed_record_alias(node) {
                        emit(Namespace::Constructor, None, name, Site::Declaration, bound);
                    }
                }
            }
            "port_annotation" => {
                if let Some(name) = node.child_by_field_name("name") {
                    emit(Namespace::Value, None, name, Site::Declaration, bound);
                }
            }
            "module_declaration" | "import_clause" => {
                let site = if node.kind() == "module_declaration" {
                    Site::OwnModule
                } else {
                    match node.child_by_field_name("moduleName") {
                        Some(module) => Site::ImportOf(text(module, source)),
                        None => continue,
                    }
                };
                if let Some(list) = node.child_by_field_name("exposing") {
                    let mut cursor = list.walk();
                    for entry in list.named_children(&mut cursor) {
                        let (namespace, kind) = match entry.kind() {
                            "exposed_value" => (Namespace::Value, "lower_case_identifier"),
                            "exposed_type" => (Namespace::Type, "upper_case_identifier"),
                            _ => continue,
                        };
                        if let Some(name) = child_of_kind(entry, kind) {
                            emit(namespace, None, name, site, bound);
                        }
                    }
                }
                continue;
            }
            "value_declaration" => {
                if let Some(left) = node.child_by_field_name("functionDeclarationLeft") {
                    let mut cursor = left.walk();
                    for (index, child) in left.children(&mut cursor).enumerate() {
                        if index == 0 {
                            if top_level {
                                emit(Namespace::Value, None, child, Site::Declaration, bound);
                            }
                        } else {
                            collect_pattern_names(child, source, bound);
                        }
                    }
                }
            }
            // Each name counts in all the declarations and in the body
            "let_in_expr" => {
                let mut cursor = node.walk();
                for declaration in node.children_by_field_name("valueDeclaration", &mut cursor) {
                    bound.extend(bound_names(declaration, source));
                }
            }
            "anonymous_function_expr" => {
                let mut cursor = node.walk();
                for param in node.children_by_field_name("param", &mut cursor) {
                    collect_pattern_names(param, source, bound);
                }
            }
            "case_of_branch" => {
                if let Some(pattern) = node.child_by_field_name("pattern") {
                    collect_pattern_names(pattern, source, bound);
                }
            }
            _ => {}
        }

        if bound.len() > depth {
            stack.push(WalkStep::Truncate(depth));
        }
        let kind = node.kind();
        children_buf.clear();
        let mut cursor = node.walk();
        children_buf.extend(node.children(&mut cursor));
        for child in children_buf.drain(..).rev() {
            stack.push(WalkStep::Visit(child, Some(kind)));
        }
    }
}

/// What the rename of a target finds in one module.
#[derive(Default)]
struct Findings {
    /// The uses of the target that are written without a qualifier, each with
    /// the local bindings in force there
    unqualified: Vec<(Range, Vec<String>)>,
    /// Every place that names the target
    uses: Vec<Range>,
    /// Unqualified uses of the new name that no local binding holds
    new_name_uses: Vec<Range>,
}

/// One module as the resolver sees it, with the syntax tree and the text that
/// the index holds for it
pub(super) struct ModuleView<'w> {
    pub(super) module: &'w ElmModule,
    pub(super) uri: Url,
    pub(super) tree: Arc<Tree>,
    pub(super) source: Arc<str>,
    /// The tree has all of the text, which one that was read for some names can
    /// lack much of
    pub(super) is_whole: bool,
}

/// How much of a module somebody needs who is after uses of some names
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reading {
    /// The declarations that have one of the names, and what stands above them all
    Named,
    /// All of it, where it is not too long
    Whole,
}

/// The places in one module that name a target
pub struct ModuleUses {
    pub uri: Url,
    /// Each place, and whether it is the name in the target's declaration
    pub places: Vec<(Range, bool)>,
}

/// The places in one module that name any of several targets, with the text
/// and the syntax tree that they were read from
pub struct ModuleUsesOfEach<'w> {
    pub uri: Url,
    pub module_name: String,
    pub source: Arc<str>,
    pub tree: Arc<Tree>,
    /// Each place, the index of the target that it names, and whether it is
    /// the name in that target's declaration
    pub places: Vec<(usize, Range, bool)>,
    module: &'w ElmModule,
    workspace: &'w Workspace,
    declared: &'w BTreeMap<String, Declared>,
}

impl ModuleUsesOfEach<'_> {
    /// All the variants of the type that one belongs to which the module names
    /// so, if the project or the core library declares it
    pub fn variants_beside(&self, qualifier: Option<&str>, name: &str) -> Option<Vec<String>> {
        let written = Occurrence {
            namespace: Namespace::Constructor,
            qualifier,
            name,
            range: Range::default(),
            site: Site::Use,
        };
        let home = self
            .workspace
            .resolve_occurrence(self.declared, self.module, &written, &[]);
        match home.and_then(|home| self.declared.get(home)) {
            Some(own) => own.variants_alongside(name).cloned(),
            None => core_variants(home.or(qualifier), name),
        }
    }

    /// What stands in front of a name of the module `home` where this one
    /// uses it, or `None` where it does not import that one
    pub fn qualifier_for(&self, home: &str) -> Option<String> {
        if self.module_name == home {
            return Some(String::new());
        }
        let mut imports = self.module.imports.iter();
        let import = imports.find(|import| import.module_name == home)?;
        Some(format!("{}.", import.qualifier()))
    }
}

/// The parent of the name at this place
pub(super) fn holder_of<'t>(tree: &'t Tree, range: &Range) -> Option<tree_sitter::Node<'t>> {
    tree.root_node()
        .descendant_for_point_range(to_point(range.start), to_point(range.end))?
        .parent()
}

/// Whether the position lies in the range. Its end counts, so a cursor right
/// behind the last letter of a name still names it.
fn contains(range: &Range, position: Position) -> bool {
    range.start <= position && position <= range.end
}

impl Workspace {
    /// The top-level names declared by every non-Evergreen project module,
    /// built from the already-indexed symbols without parsing syntax trees.
    pub(super) fn all_declarations(&self) -> BTreeMap<String, Declared> {
        self.iter_non_evergreen_modules()
            .map(|(module, _)| (module.module_name.clone(), Declared::from_module(module)))
            .collect()
    }

    /// The syntax tree of a file with its text. Of a long file, which takes
    /// seconds to parse, it has only the declarations whose code is wanted, and
    /// of a long record or its type only the fields.
    pub fn parse_wanted(
        &self,
        uri: &str,
        is_wanted: impl Fn(&str) -> bool,
    ) -> Option<(Arc<Tree>, Arc<str>)> {
        let source = self.source_arc(uri)?;
        if source.len() <= LONG_SOURCE {
            return self.parse_uri(uri);
        }
        Some((self.parse_parts(&source, is_wanted)?, source))
    }

    /// The syntax tree of a file with its text, for what stands at a position
    /// of it. That of a long file has only the declaration around that place.
    pub(super) fn parse_at(&self, uri: &str, at: Position) -> Option<(Arc<Tree>, Arc<str>)> {
        let source = self.source_arc(uri)?;
        if source.len() <= LONG_SOURCE {
            return self.parse_uri(uri);
        }
        let tree = self.parser.parse_around(&source, to_point(at))?;
        Some((Arc::new(tree), source))
    }

    /// The syntax tree of the declarations of a text whose code is wanted
    pub(super) fn parse_parts(
        &self,
        source: &str,
        is_wanted: impl Fn(&str) -> bool,
    ) -> Option<Arc<Tree>> {
        let stretches = Parts::of(&self.parser, source).wanted(source, is_wanted);
        let tree = self.parser.parse_stretches(source, &stretches);
        tree.map(Arc::new)
    }

    /// The syntax tree of the types that a text declares
    pub(super) fn parse_types(&self, source: &str) -> Option<Arc<Tree>> {
        let stretches = lines_of_types(source, |_| true);
        let tree = self.parser.parse_stretches(source, &stretches);
        tree.map(Arc::new)
    }

    /// The syntax tree of a file with its text, for all of a type that it
    /// declares. That of a long file has nothing else.
    pub(super) fn parse_type(&self, uri: &str, type_name: &str) -> Option<(Arc<Tree>, Arc<str>)> {
        let source = self.source_arc(uri)?;
        if source.len() <= LONG_SOURCE {
            return self.parse_uri(uri);
        }
        let stretches = lines_of_types(&source, |name| name == type_name);
        let tree = self.parser.parse_stretches(&source, &stretches)?;
        Some((Arc::new(tree), source))
    }

    /// Parse a single non-Evergreen project module at `path`.
    pub(super) fn module_view_at(
        &self,
        path: &std::path::Path,
    ) -> Outcome<Option<ModuleView<'_>>> {
        self.view_with(path, |uri| {
            let (tree, source) = self.parse_uri(uri)?;
            Some((tree, source, true))
        })
    }

    /// As `module_view_at`, with what `parse_wanted` reads of a long file
    pub(super) fn view_at(
        &self,
        path: &std::path::Path,
        is_wanted: impl Fn(&str) -> bool,
    ) -> Outcome<Option<ModuleView<'_>>> {
        self.view_with(path, |uri| {
            let (tree, source) = self.parse_wanted(uri, is_wanted)?;
            let is_whole = source.len() <= LONG_SOURCE;
            Some((tree, source, is_whole))
        })
    }

    /// As `module_view_at`, with nothing but the types that the module declares
    pub(super) fn types_view_at(
        &self,
        path: &std::path::Path,
    ) -> Outcome<Option<ModuleView<'_>>> {
        self.view_with(path, |uri| {
            let source = self.source_arc(uri)?;
            Some((self.parse_types(&source)?, source, false))
        })
    }

    fn view_with(
        &self,
        path: &std::path::Path,
        parse: impl FnOnce(&str) -> Option<(Arc<Tree>, Arc<str>, bool)>,
    ) -> Outcome<Option<ModuleView<'_>>> {
        let Some(module) = self.find_module_by_path(path) else {
            return Ok(None);
        };
        if is_evergreen(&module.path) {
            return Ok(None);
        }
        let Ok(uri) = Url::from_file_path(&module.path) else {
            return Ok(None);
        };
        if let Some((tree, source, is_whole)) = parse(uri.as_str()) {
            return Ok(Some(ModuleView {
                module,
                uri,
                tree,
                source,
                is_whole,
            }));
        }
        let source: Arc<str> = Arc::from(std::fs::read_to_string(&module.path)?);
        let tree = Arc::new(
            self.parser
                .parse(&source)
                .ok_or_else(|| Failure::from(format!("{} could not be parsed", module.path.display())))?,
        );
        Ok(Some(ModuleView {
            module,
            uri,
            tree,
            source,
            is_whole: true,
        }))
    }

    /// Stream non-Evergreen project modules accepted by `predicate` in path
    /// order, parsing one syntax tree per worker thread and dropping it as
    /// soon as `f` finishes so bulk operations stay low-memory. `f` is after
    /// uses of the `names`: the tree of a module can lack the declarations that
    /// have none of them, and that of a long one always does.
    pub(super) fn map_modules_naming<'w, T: Send>(
        &'w self,
        names: &Names,
        reading: Reading,
        predicate: impl Fn(&ElmModule, &str) -> bool + Sync,
        f: impl Fn(&ModuleView<'w>) -> T + Sync,
    ) -> Outcome<Vec<T>> {
        let modules: Vec<(&ElmModule, Url)> = self.iter_non_evergreen_modules().collect();
        // The text of a module, and whether it is one of those
        let looked_at = in_parallel(&modules, |(module, uri)| {
            let text = self.source_arc(uri.as_str());
            let can_be = text.as_ref().is_none_or(|text| predicate(module, text));
            (text, can_be)
        });
        let mut candidates: Vec<(&ElmModule, Url, Option<Arc<str>>)> = modules
            .into_iter()
            .zip(looked_at)
            .filter(|(_, (_, can_be))| *can_be)
            .map(|((module, uri), (text, _))| (module, uri, text))
            .collect();
        candidates.sort_by(|a, b| a.0.path.cmp(&b.0.path));
        let is_few = candidates.len() <= 16;

        let results: Vec<Outcome<Option<T>>> =
            in_parallel(&candidates, |(module, uri, cached_source)| {
                let source: Arc<str> = match cached_source {
                    Some(src) => Arc::clone(src),
                    None => {
                        let text = std::fs::read_to_string(&module.path)?;
                        if !predicate(module, &text) {
                            return Ok(None);
                        }
                        Arc::from(text)
                    }
                };
                let kept = self.kept_tree(uri.as_str(), &source);
                let is_whole =
                    kept.is_some() || (reading == Reading::Whole && source.len() <= LONG_SOURCE);
                let parsed = || self.parser.parse(&source).map(Arc::new);
                let tree = match kept {
                    Some(tree) => Some(tree),
                    None if !is_whole => self.parse_parts(&source, |code| names.is_any_in(code)),
                    // Those of a few modules are kept for the next call
                    None if is_few => {
                        let kept = self.parse_uri(uri.as_str()).map(|(tree, _)| tree);
                        kept.or_else(parsed)
                    }
                    None => parsed(),
                };
                let tree = tree.ok_or_else(|| {
                    Failure::from(format!("{} could not be parsed", module.path.display()))
                })?;
                let view = ModuleView {
                    module,
                    uri: uri.clone(),
                    tree,
                    source,
                    is_whole,
                };
                Ok(Some(f(&view)))
            });

        let mut out = Vec::with_capacity(results.len());
        for item in results {
            if let Some(val) = item? {
                out.push(val);
            }
        }
        Ok(out)
    }

    /// What a module declares, one of the project or of a package
    pub(super) fn declared_in<'d>(
        &'d self,
        declared: &'d BTreeMap<String, Declared>,
        module: &str,
    ) -> Option<&'d Declared> {
        declared
            .get(module)
            .or_else(|| Some(&self.packages().module(module)?.declared))
    }

    /// Whether `module` lets other modules see the name
    pub(super) fn module_exposes(
        &self,
        declared: &BTreeMap<String, Declared>,
        module: &str,
        namespace: Namespace,
        name: &str,
    ) -> bool {
        let Some(own) = declared.get(module) else {
            let of_package = self.packages().module(module);
            return of_package.is_some_and(|module| module.exposes(namespace, name));
        };
        let exposing = match self.modules.get(module) {
            Some(elm_module) => &elm_module.exposing,
            None => return false,
        };
        match exposing {
            ExposingInfo::All => own.has(namespace, name),
            ExposingInfo::Explicit(listed) => exposed_in(listed, own, namespace, name),
        }
    }

    /// Whether an import makes the name usable without a qualifier.
    pub(super) fn import_exposes(
        &self,
        declared: &BTreeMap<String, Declared>,
        import: &ImportInfo,
        namespace: Namespace,
        name: &str,
    ) -> bool {
        match &import.exposing {
            ExposingInfo::All => {
                self.module_exposes(declared, &import.module_name, namespace, name)
            }
            ExposingInfo::Explicit(listed) => match declared.get(&import.module_name) {
                Some(own) => exposed_in(listed, own, namespace, name),
                // Which type a constructor is of, only its package tells
                None if namespace == Namespace::Constructor => {
                    let of_package = self.packages().module(&import.module_name);
                    of_package.is_some_and(|module| module.is_in(listed, namespace, name))
                }
                None => exposed_in(listed, &Declared::default(), namespace, name),
            },
        }
    }

    /// Whether an import gives a name bare for all that is known. One that takes
    /// all of a module that the index does not have can give any.
    pub(super) fn gives(
        &self,
        declared: &BTreeMap<String, Declared>,
        import: &ImportInfo,
        namespace: Namespace,
        name: &str,
    ) -> bool {
        let module = import.module_name.as_str();
        let is_known = is_default_import(module) || self.declared_in(declared, module).is_some();
        self.import_exposes(declared, import, namespace, name)
            || default_home(namespace, name) == Some(module)
            || (!is_known && matches!(import.exposing, ExposingInfo::All))
    }

    /// Whether the imports of a module, but for those of `except`, give it a name
    /// bare, the default ones as well
    pub(super) fn is_imported(
        &self,
        declared: &BTreeMap<String, Declared>,
        module: &ElmModule,
        except: &str,
        namespace: Namespace,
        name: &str,
    ) -> bool {
        let mut all = module.imports.iter().chain(DEFAULT_IMPORTS.iter());
        all.any(|it| it.module_name != except && self.gives(declared, it, namespace, name))
    }

    /// Whether a module has nothing by this name, bare, but what `of` can give it
    pub(super) fn is_free_in(
        &self,
        declared: &BTreeMap<String, Declared>,
        module: &ElmModule,
        of: &str,
        namespace: Namespace,
        name: &str,
    ) -> bool {
        !declared[&module.module_name].has(namespace, name)
            && !self.is_imported(declared, module, of, namespace, name)
    }

    /// The qualifier under which code with these imports has some names of
    /// `module`: that of an import, or the whole name for one that it would import
    /// anew. `None` where each means another module as well, for one of these names
    /// or, with a new import, for any that the code has already.
    pub(super) fn qualifier_in<'i>(
        &self,
        declared: &BTreeMap<String, Declared>,
        imports: &'i [ImportInfo],
        module: &'i str,
        names: &[(Namespace, &str)],
    ) -> Option<&'i str> {
        let all = || imports.iter().chain(DEFAULT_IMPORTS.iter());
        let mut own = all().filter(|it| it.module_name == module).peekable();
        let is_new = own.peek().is_none();
        // One that the index does not have can expose any
        let has_one = |other: &str| {
            let mut names = names.iter();
            self.declared_in(declared, other).is_none()
                || names
                    .any(|(namespace, name)| self.module_exposes(declared, other, *namespace, name))
        };
        let is_shared = |qualifier: &str| {
            let mut others = all().filter(|it| it.module_name != module);
            others.any(|it| it.qualifier() == qualifier && (is_new || has_one(&it.module_name)))
        };
        let own = own.map(ImportInfo::qualifier);
        own.chain(is_new.then_some(module))
            .find(|it| !is_shared(it))
    }

    /// The module that a name resolves to, or `None` for a local binding, for one
    /// of a default import and for a name that the index cannot place.
    pub(super) fn resolve_occurrence<'v>(
        &self,
        declared: &BTreeMap<String, Declared>,
        module: &'v ElmModule,
        occurrence: &Occurrence<'v>,
        bound: &[&str],
    ) -> Option<&'v str> {
        let own = &module.module_name;
        match occurrence.site {
            Site::Declaration | Site::OwnModule => return Some(own),
            Site::ImportOf(module) => return Some(module),
            Site::Use => {}
        }
        let imports = &module.imports;
        if let Some(qualifier) = occurrence.qualifier {
            // An alias replaces the module's name as its qualifier. Imports
            // can share one, the default ones as well, and then the one that
            // exposes the name is meant.
            let is_so_called = |import: &&ImportInfo| import.qualifier() == qualifier;
            let has_it = |import: &&ImportInfo| {
                let (namespace, name) = (occurrence.namespace, occurrence.name);
                self.module_exposes(declared, &import.module_name, namespace, name)
            };
            let mut so_called = imports.iter().filter(is_so_called);
            let mut meant = so_called.clone().find(has_it);
            if meant.is_none() {
                let mut defaults = DEFAULT_IMPORTS.iter().filter(is_so_called);
                if defaults.any(|import| has_it(&import)) {
                    return None;
                }
                meant = so_called.next();
            }
            return meant.map(|import| import.module_name.as_str());
        }
        if occurrence.namespace == Namespace::Value && bound.contains(&occurrence.name) {
            return None;
        }
        // A top-level declaration takes precedence over what imports expose
        if declared
            .get(own.as_str())
            .is_some_and(|own| own.has(occurrence.namespace, occurrence.name))
        {
            return Some(own);
        }
        imports
            .iter()
            .find(|import| {
                self.import_exposes(declared, import, occurrence.namespace, occurrence.name)
            })
            .map(|import| import.module_name.as_str())
    }

    /// Whether a type of the module is a record alias, whose constructor is
    /// the alias itself. A variant called like its type, as in
    /// `type Email = Email String`, is a name of its own that a rename of the
    /// type leaves alone.
    pub fn is_record_alias(&self, module: &str, type_name: &str) -> bool {
        self.modules.get(module).is_some_and(|elm_module| {
            elm_module
                .symbols
                .iter()
                .any(|sym| sym.name == type_name && sym.is_record_alias)
        })
    }

    /// The places that a rename of the target to `new_name` changes: every
    /// place that names the target, its declaration and its entries in
    /// exposing lists among them, in a fixed order. `Err` holds the reason
    /// when the rename would make a name mean something else than it does
    /// now, which names the file and line. Such a rename can compile and still
    /// be wrong, so it must not be done.
    pub fn rename_references(
        &self,
        target: &Target,
        new_name: &str,
    ) -> Outcome<Result<Vec<Location>, String>> {
        let declared = self.all_declarations();
        let target_is_default = is_default_import(target.module);
        let names = Names::of([target.name, new_name])?;
        let scanned = self.map_modules_naming(
            &names,
            Reading::Named,
            |module, source| {
                let related = module.module_name == target.module
                    || target_is_default
                    || module
                        .imports
                        .iter()
                        .any(|imp| imp.module_name == target.module);
                related && (module.module_name == target.module || names.is_any_in(source))
            },
            |view| {
                let found = self.resolve_target_in_one(view, &declared, target, new_name);
                let home_shadow = if view.module.module_name == target.module
                    && target.namespace == Namespace::Value
                {
                    local_binding(view.tree.root_node(), &view.source, &|name| {
                        name == new_name
                    })
                    .map(range_of)
                } else {
                    None
                };
                (view.module.module_name.clone(), view.uri.clone(), found, home_shadow)
            },
        )?;
        if let Some(reason) = self.rename_conflict(&scanned, &declared, target, new_name) {
            return Ok(Err(reason));
        }
        Ok(Ok(scanned
            .into_iter()
            .flat_map(|(_, uri, found, _)| {
                let locate = move |range| Location::new(uri.clone(), range);
                found.uses.into_iter().map(locate)
            })
            .collect()))
    }

    /// The top-level declaration of the project that the name at this place
    /// resolves to: its module, its name and its namespace. `None` for a
    /// local variable, a field, a name of a package and a place that names
    /// nothing.
    pub fn target_at(
        &self,
        uri: &Url,
        position: Position,
    ) -> Outcome<Option<(String, String, Namespace)>> {
        let path = match uri.to_file_path() {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let Some(module) = self.find_module_by_path(&path) else {
            return Ok(None);
        };
        if is_evergreen(&module.path) {
            return Ok(None);
        }
        let Some((tree, source)) = self.parse_uri(uri.as_str()) else {
            return Ok(None);
        };
        let mut declared = BTreeMap::new();
        declared.insert(module.module_name.clone(), Declared::from_module(module));
        for imp in &module.imports {
            if let Some(imported) = self.modules.get(&imp.module_name) {
                declared
                    .entry(imported.module_name.clone())
                    .or_insert_with(|| Declared::from_module(imported));
            }
        }
        for def_imp in DEFAULT_IMPORTS.iter() {
            if let Some(imported) = self.modules.get(&def_imp.module_name) {
                declared
                    .entry(imported.module_name.clone())
                    .or_insert_with(|| Declared::from_module(imported));
            }
        }
        let view = ModuleView {
            module,
            uri: uri.clone(),
            tree,
            source,
            is_whole: true,
        };
        let mut found = None;
        let mut visit = |occurrence: Occurrence, bound: &[&str]| {
            if found.is_some() || !contains(&occurrence.range, position) {
                return;
            }
            found = self
                .resolve_occurrence(&declared, view.module, &occurrence, bound)
                .filter(|module| {
                    declared
                        .get(*module)
                        .is_some_and(|own| own.has(occurrence.namespace, occurrence.name))
                })
                .map(|module| {
                    (
                        module.to_string(),
                        occurrence.name.to_string(),
                        occurrence.namespace,
                    )
                });
        };
        walk(
            view.tree.root_node(),
            &view.source,
            &mut Vec::new(),
            &mut visit,
        );
        Ok(found)
    }

    /// Every place that names the target, its declaration and its entries in
    /// exposing lists among them, module by module in the order of their
    /// paths. A use that the compiler resolves to something else, such as a
    /// namesake in another module, a local variable or a string, is none.
    pub fn uses_of(&self, target: &Target) -> Outcome<Vec<ModuleUses>> {
        self.map_uses_of_each(std::slice::from_ref(target), |module| ModuleUses {
            uri: module.uri.clone(),
            places: module
                .places
                .iter()
                .map(|(_, range, is_declaration)| (*range, *is_declaration))
                .collect(),
        })
    }

    /// Stream each module naming any of `targets`, calling `f` while its syntax
    /// tree is live on the worker thread and dropping the tree immediately. A
    /// place is there once for each target that it names, should one come twice.
    pub fn map_uses_of_each<T: Send>(
        &self,
        targets: &[Target],
        f: impl Fn(&ModuleUsesOfEach) -> T + Sync,
    ) -> Outcome<Vec<T>> {
        let declared = self.all_declarations();
        // By module, what is wanted of it
        let mut homes: BTreeMap<&str, Vec<&Target>> = BTreeMap::new();
        // By namespace and name, the targets that are called so
        let mut wanted: HashMap<(Namespace, &str), Vec<usize>> = HashMap::new();
        for (index, target) in targets.iter().enumerate() {
            homes.entry(target.module).or_default().push(target);
            let called_so = wanted.entry((target.namespace, target.name));
            called_so.or_default().push(index);
        }
        let homes = homes.into_iter().map(|(home, targets)| {
            let mut spaces = targets.iter().map(|target| target.namespace);
            let are_constructors = spaces.all(|space| space == Namespace::Constructor);
            let names = Names::of(targets.iter().map(|target| target.name))?;
            Ok((home, names, are_constructors))
        });
        let homes = homes.collect::<Outcome<Vec<_>>>()?;
        let can_name_one = |module: &ElmModule, source: &str| {
            homes.iter().any(|(home, names, are_constructors)| {
                let is_home = module.module_name == *home;
                let mut imports = module.imports.iter();
                let is_related = is_home
                    || is_default_import(home)
                    || imports.any(|import| import.module_name == *home);
                is_related
                    && names.is_any_in(source)
                    // The name of a record alias stands in the types of many modules
                    && (is_home || !are_constructors || names.is_any_in_a_value(source))
            })
        };
        let names = Names::of(targets.iter().map(|target| target.name))?;
        let items = self.map_modules_naming(&names, Reading::Named, can_name_one, |view| {
            let mut places = Vec::new();
            let mut visit = |occurrence: Occurrence, bound: &[&str]| {
                let called_so = wanted.get(&(occurrence.namespace, occurrence.name));
                let Some(called_so) = called_so else {
                    return;
                };
                let home = self.resolve_occurrence(&declared, view.module, &occurrence, bound);
                let is_declaration = occurrence.site == Site::Declaration;
                let meant = called_so
                    .iter()
                    .filter(|at| home == Some(targets[**at].module));
                places.extend(meant.map(|at| (*at, occurrence.range, is_declaration)));
            };
            walk(
                view.tree.root_node(),
                &view.source,
                &mut Vec::new(),
                &mut visit,
            );
            if places.is_empty() {
                return None;
            }
            let module_uses = ModuleUsesOfEach {
                places,
                uri: view.uri.clone(),
                module_name: view.module.module_name.clone(),
                source: Arc::clone(&view.source),
                tree: Arc::clone(&view.tree),
                module: view.module,
                workspace: self,
                declared: &declared,
            };
            Some(f(&module_uses))
        })?;
        Ok(items.into_iter().flatten().collect())
    }

    /// Why renaming the target to `new_name` would change what a name means:
    /// a use of the target would come to mean something else, or a use of
    /// something else would come to mean the target.
    fn rename_conflict(
        &self,
        scanned: &[(String, Url, Findings, Option<Range>)],
        declared: &BTreeMap<String, Declared>,
        target: &Target,
        new_name: &str,
    ) -> Option<String> {
        let what = match target.namespace {
            Namespace::Value => "function",
            Namespace::Type => "type",
            Namespace::Constructor => "variant",
        };
        for (module_name, _, found, home_shadow) in scanned {
            let Some(module) = self.modules.get(module_name) else {
                continue;
            };
            let own = declared.get(&module.module_name);
            let is_home = module.module_name == target.module;
            let declares_new_name = own.is_some_and(|own| own.has(target.namespace, new_name));

            if is_home && declares_new_name {
                return Some(format!(
                    "{} already declares a {} {}",
                    module.module_name, what, new_name
                ));
            }
            // Elm takes a local variable of the name of a top-level value of
            // its own module for an error, wherever it stands
            if let Some(range) = home_shadow {
                return Some(format!(
                    "at {} a local {} would shadow the renamed {}, which Elm does not allow",
                    self.place(&module.path, range),
                    new_name,
                    what
                ));
            }
            for (range, bound) in &found.unqualified {
                if target.namespace == Namespace::Value && bound.iter().any(|name| name == new_name)
                {
                    return Some(format!(
                        "at {} a local {} would hide the renamed {}",
                        self.place(&module.path, range),
                        new_name,
                        what
                    ));
                }
                if is_home {
                    continue;
                }
                if declares_new_name {
                    return Some(format!(
                        "at {} {} would name the {} that {} declares",
                        self.place(&module.path, range),
                        new_name,
                        new_name,
                        module.module_name
                    ));
                }
                let other = module.imports.iter().find(|import| {
                    import.module_name != target.module
                        && self.import_exposes(declared, import, target.namespace, new_name)
                });
                if let Some(other) = other {
                    return Some(format!(
                        "at {} {} would also be the {} that the import of {} exposes",
                        self.place(&module.path, range),
                        new_name,
                        new_name,
                        other.module_name
                    ));
                }
            }
            // Where the renamed target is visible unqualified, a use of the new
            // name that means something else now would mean the target then. A
            // module's own declaration of the new name keeps its uses.
            if self.sees_bare(declared, module, target) && (is_home || !declares_new_name) {
                if let Some(range) = found.new_name_uses.first() {
                    let place = self.place(&module.path, range);
                    return Some(taken_place(
                        &place,
                        new_name,
                        &format!("the renamed {what}"),
                    ));
                }
            }
        }
        None
    }

    /// Whether a module has the target without a qualifier: its own module does,
    /// and one with an import that exposes it
    fn sees_bare(
        &self,
        declared: &BTreeMap<String, Declared>,
        module: &ElmModule,
        target: &Target,
    ) -> bool {
        let mut imports = module.imports.iter();
        module.module_name == target.module
            || imports.any(|import| {
                import.module_name == target.module
                    && self.import_exposes(declared, import, target.namespace, target.name)
            })
    }

    /// Why the type of `beside` cannot get another variant of this name, or `None`:
    /// it would take the place of something else where that one stands bare
    pub(super) fn new_variant_conflict(
        &self,
        declared: &BTreeMap<String, Declared>,
        beside: &Target,
        name: &str,
    ) -> Outcome<Option<String>> {
        let namespace = Namespace::Constructor;
        let has_its_own = |module: &ElmModule| declared[&module.module_name].has(namespace, name);
        let names = Names::of([name])?;
        let found = self.map_modules_naming(
            &names,
            Reading::Named,
            |module, source| {
                names.is_any_in(source)
                    && !has_its_own(module)
                    && self.sees_bare(declared, module, beside)
            },
            |view| {
                let mut first = None;
                let mut visit = |occurrence: Occurrence, bound: &[&str]| {
                    let is_so_called = (occurrence.namespace, occurrence.name) == (namespace, name);
                    if first.is_none() && is_so_called && is_bare_use(&occurrence, bound) {
                        first = Some(self.place(&view.module.path, &occurrence.range));
                    }
                };
                let root = view.tree.root_node();
                walk(root, &view.source, &mut Vec::new(), &mut visit);
                first
            },
        )?;
        let place = found.into_iter().flatten().next();
        Ok(place.map(|place| taken_place(&place, name, "the new variant")))
    }

    fn resolve_target_in_one(
        &self,
        view: &ModuleView,
        declared: &BTreeMap<String, Declared>,
        target: &Target,
        new_name: &str,
    ) -> Findings {
        let mut found = Findings::default();
        // Every finding spells the target's name or the new one
        if !view.source.contains(target.name) && !view.source.contains(new_name) {
            return found;
        }
        let mut visit = |occurrence: Occurrence, bound: &[&str]| {
            if occurrence.namespace != target.namespace {
                return;
            }
            if occurrence.name == new_name && is_bare_use(&occurrence, bound) {
                found.new_name_uses.push(occurrence.range);
            }
            if occurrence.name != target.name {
                return;
            }
            if self.resolve_occurrence(declared, view.module, &occurrence, bound)
                != Some(target.module)
            {
                return;
            }
            if occurrence.qualifier.is_none() && occurrence.site == Site::Use {
                found.unqualified.push((
                    occurrence.range,
                    bound.iter().map(|name| name.to_string()).collect(),
                ));
            }
            found.uses.push(occurrence.range);
        };
        walk(
            view.tree.root_node(),
            &view.source,
            &mut Vec::new(),
            &mut visit,
        );
        found
    }
}

/// Whether a name stands for something without a qualifier, and for no local one
fn is_bare_use(occurrence: &Occurrence, bound: &[&str]) -> bool {
    let is_local = occurrence.namespace == Namespace::Value && bound.contains(&occurrence.name);
    occurrence.qualifier.is_none() && occurrence.site == Site::Use && !is_local
}

/// Why a name is taken, for the agent
fn taken_place(place: &str, name: &str, newcomer: &str) -> String {
    format!("at {place} {name} names something else, which {newcomer} would take the place of")
}

/// Whether an explicit exposing list lets the name out of a module that
/// declares `own`. `Type(..)` lets out the type and its variants, and a record
/// alias lets out its constructor under its own name.
pub(super) fn exposed_in(
    listed: &[String],
    own: &Declared,
    namespace: Namespace,
    name: &str,
) -> bool {
    match namespace {
        Namespace::Value => listed.iter().any(|entry| entry == name),
        Namespace::Type => listed
            .iter()
            .any(|entry| entry == name || entry.strip_suffix("(..)") == Some(name)),
        Namespace::Constructor => listed.iter().any(|entry| {
            let (type_name, all) = match entry.strip_suffix("(..)") {
                Some(type_name) => (type_name, true),
                None => (entry.as_str(), false),
            };
            own.constructors_of
                .get(type_name)
                .is_some_and(|constructors| {
                    constructors.iter().any(|constructor| constructor == name)
                        && (all || own.record_aliases.contains(type_name))
                })
        }),
    }
}
