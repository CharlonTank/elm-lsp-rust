//! Which record a use of a field belongs to, found by type inference over the
//! whole project.
//!
//! Elm's records are structural. Two uses of a field `title` belong to the
//! same record when the compiler unifies the records they stand on, and a
//! rename has to change both or neither. So every field of a record type gets
//! a slot, and unification joins the slots of the fields it matches up. An
//! alias, a variant with a record and a record in an annotation give their
//! slots once, and each expansion or instance of them shares those slots.
//! A generic function such as `getTitle : { a | title : String } -> String`
//! thus joins the field of every record that is passed to it, which is what
//! renaming that field asks for.
//!
//! The types of packages come from their sources, which the compiler keeps
//! in its cache of packages, starting from the modules the project imports.
//!
//! Where the inference cannot type something, a name it cannot resolve or a
//! construct it does not know, it marks the declaration as uncertain. A use of
//! the field there that no record claims is then one it cannot place, and the
//! rename refuses rather than guess.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

use lsp_types::{Position, Range, Url};
use tree_sitter::{Node, Tree};

use crate::elm_scan::{
    code_of, place_in, scan_elm_decls, scan_elm_header, strip_annotated_package_bodies, DeclEntry,
    DeclKind, DeclSpan, HeaderExposing,
};
use crate::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};
use crate::parser::{child_of_kind, is_closed_record_alias, ElmParser, TreeCache, LONG_SOURCE};

type Name = Rc<str>;

#[cfg(test)]
thread_local! {
    /// The work of the inference on this thread by kind, which the tests hold
    /// against the size of the project they give it
    static WORK: std::cell::RefCell<HashMap<&'static str, usize>> = Default::default();
}

/// Count `amount` of the work of `kind`. Only the tests count it.
macro_rules! count_work {
    ($kind:literal, $amount:expr) => {
        #[cfg(test)]
        WORK.with(|work| *work.borrow_mut().entry($kind).or_default() += $amount);
    };
}

/// A module of the project as the index holds it
pub struct SourceModule<'t> {
    pub uri: &'t str,
    pub source: &'t str,
    pub source_arc: Option<&'t Arc<str>>,
    pub tree: Option<&'t Tree>,
}

/// One edit of a field rename
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldEdit {
    pub uri: String,
    pub range: Range,
}

/// The name of the field that the identifier at `node` stands for, where it
/// is one: in a record type, an access, an accessor, a record expression or a
/// record pattern.
pub fn field_name_at<'a>(node: Node, source: &'a str) -> Option<&'a str> {
    if node.kind() != "lower_case_identifier" {
        return None;
    }
    let parent = node.parent()?;
    let is_field = match parent.kind() {
        "field_type" | "field" => parent
            .child_by_field_name("name")
            .is_some_and(|name| name.id() == node.id()),
        "field_access_expr" | "field_accessor_function_expr" => true,
        "lower_pattern" => parent
            .parent()
            .is_some_and(|grand| grand.kind() == "record_pattern"),
        _ => false,
    };
    is_field.then(|| &source[node.byte_range()])
}

/// Cached stripped signature text and module path listings of Elm package modules across calls.
/// Keeps no `tree_sitter::Tree` in memory between calls.
#[derive(Default)]
pub struct PackageCache {
    files: Mutex<HashMap<PathBuf, Arc<String>>>,
    dir_index: Mutex<HashMap<PathBuf, Vec<(String, PathBuf)>>>,
}

/// The uses of a field that the inference found
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found<T> {
    pub uses: T,
    /// Why there can be more of them, where code that it could not type names such a field
    pub doubt: Option<Doubt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doubt {
    pub reason: String,
    /// The answer to somebody who has to know every use
    pub refusal: String,
}

impl<T> Found<T> {
    /// The uses, for a caller that nothing tells of a missing one later on
    pub fn all(self) -> Result<T, String> {
        match self.doubt {
            Some(doubt) => Err(doubt.refusal),
            None => Ok(self.uses),
        }
    }

    /// The uses for a draft, which is compiled before it is written, so that a
    /// missing one comes out. Without a draft, a doubt is a refusal.
    pub fn in_draft(self, is_draft: bool) -> Result<Self, String> {
        match self.doubt {
            Some(doubt) if !is_draft => Err(doubt.refusal),
            doubt => Ok(Found {
                uses: self.uses,
                doubt,
            }),
        }
    }

    pub fn map<U>(self, change: impl FnOnce(T) -> U) -> Found<U> {
        Found {
            uses: change(self.uses),
            doubt: self.doubt,
        }
    }
}

/// The uses of a field that removing it from its record changes
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldRemoval {
    /// The field in record types, accesses, accessors, record expressions and record patterns
    pub fields: Vec<FieldEdit>,
    /// The uses of the variables that the record patterns among them bind
    pub bound: Vec<FieldEdit>,
    /// Uses of the record alias as a constructor (whose positional arguments follow `constructor_fields`)
    pub constructor_calls: Vec<FieldEdit>,
    /// The direct fields of the record alias in constructor argument order
    pub constructor_fields: Vec<String>,
}

/// The edits that rename the field at `at` in the module `uri` to `new_name`.
/// `None` where no field stands there. An error says why the rename is not
/// possible, and nothing is to change then.
pub fn rename_field(
    modules: &[SourceModule],
    package_dirs: &[PathBuf],
    cache: Option<&PackageCache>,
    tree_cache: Option<&Mutex<TreeCache>>,
    uri: &str,
    at: tree_sitter::Point,
    new_name: &str,
) -> Option<Result<Found<Vec<FieldEdit>>, String>> {
    infer_field(
        modules,
        package_dirs,
        cache,
        tree_cache,
        uri,
        at,
        RunMode::FieldClass,
        Some(new_name),
        |inference, node_byte| inference.plan_rename(uri, node_byte, new_name),
    )
}

/// The places that name the field at `at` in the module `uri` for the same
/// record, the variables that record patterns bind with them included, as a
/// rename of the field would change them. `None` where no field stands there.
/// An error says why the server cannot tell them.
pub fn field_references(
    modules: &[SourceModule],
    package_dirs: &[PathBuf],
    cache: Option<&PackageCache>,
    tree_cache: Option<&Mutex<TreeCache>>,
    uri: &str,
    at: tree_sitter::Point,
) -> Option<Result<Found<Vec<FieldEdit>>, String>> {
    infer_field(
        modules,
        package_dirs,
        cache,
        tree_cache,
        uri,
        at,
        RunMode::FieldClass,
        None,
        |inference, node_byte| inference.plan_references(uri, node_byte),
    )
}

/// The field in the record type that declares the field at `at` in the module
/// `uri`. `None` where no field stands there, and where the server cannot
/// tell the record or no module of the project declares it.
pub fn field_definition(
    modules: &[SourceModule],
    package_dirs: &[PathBuf],
    cache: Option<&PackageCache>,
    tree_cache: Option<&Mutex<TreeCache>>,
    uri: &str,
    at: tree_sitter::Point,
) -> Option<FieldEdit> {
    infer_field(
        modules,
        package_dirs,
        cache,
        tree_cache,
        uri,
        at,
        RunMode::Definition,
        None,
        |inference, node_byte| inference.declaration_of(uri, node_byte),
    )?
    .ok()
}

/// The uses that removing the field at `at` in the module `uri` from its
/// record changes. `None` where no field stands there. An error says why the
/// removal is not possible, and nothing is to change then.
pub fn remove_field(
    modules: &[SourceModule],
    package_dirs: &[PathBuf],
    cache: Option<&PackageCache>,
    tree_cache: Option<&Mutex<TreeCache>>,
    uri: &str,
    at: tree_sitter::Point,
) -> Option<Result<Found<FieldRemoval>, String>> {
    infer_field(
        modules,
        package_dirs,
        cache,
        tree_cache,
        uri,
        at,
        RunMode::Removal,
        None,
        |inference, node_byte| inference.plan_removal(uri, node_byte),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunMode {
    /// Single-site definition lookup: check the enclosing declaration first,
    /// only expand to callers if the declaration alone does not reach a record type.
    Definition,
    /// References or rename: find the full equivalence class of the target field.
    FieldClass,
    /// Field removal: same as FieldClass, plus collect constructor calls of the target alias.
    Removal,
}

/// Infer the records of the project for the field at `at`, and hand the
/// inference with the byte offset of the field's identifier to `plan`.
#[allow(clippy::too_many_arguments)]
fn infer_field<T: Send>(
    modules: &[SourceModule],
    package_dirs: &[PathBuf],
    cache: Option<&PackageCache>,
    tree_cache: Option<&Mutex<TreeCache>>,
    uri: &str,
    at: tree_sitter::Point,
    mode: RunMode,
    rename_to: Option<&str>,
    plan: impl FnOnce(&mut Inference, usize) -> Result<T, String> + Send,
) -> Option<Result<T, String>> {
    let start_idx = modules.iter().position(|m| m.uri == uri)?;
    let start_module = &modules[start_idx];
    let (field, node_byte) = {
        let cached = if start_module.tree.is_none() {
            start_module
                .source_arc
                .and_then(|arc| tree_cache?.lock().ok()?.get(start_module.uri, arc))
        } else {
            None
        };
        let owned = if start_module.tree.is_none() && cached.is_none() {
            let source = start_module.source;
            let parsed = Arc::new(ElmParser::new().parse_around(source, at)?);
            let is_whole = source.len() <= LONG_SOURCE;
            if let (Some(tc), Some(arc), true) = (tree_cache, start_module.source_arc, is_whole) {
                if let Ok(mut guard) = tc.lock() {
                    guard.insert(
                        start_module.uri.to_string(),
                        Arc::clone(arc),
                        Arc::clone(&parsed),
                    );
                }
            }
            Some(parsed)
        } else {
            None
        };
        let tree = start_module
            .tree
            .or(cached.as_deref())
            .or(owned.as_deref())?;
        let node = tree.root_node().descendant_for_point_range(at, at)?;
        (
            field_name_at(node, start_module.source)?.to_string(),
            node.start_byte(),
        )
    };
    // Deep expressions and types recurse deeply, so the work gets a stack of its own
    let result = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn_scoped(scope, || {
                let store = LazyStore::new(modules, package_dirs, cache, tree_cache);
                let mut inference = Inference::new(&store, &field, rename_to);
                inference.run_scoped(uri, node_byte, mode);
                plan(&mut inference, node_byte)
            })
            .map(|handle| handle.join())
    });
    Some(match result {
        Ok(Ok(plan)) => plan,
        _ => Err(format!(
            "The server could not tell the records of the field `{field}`: the type inference failed"
        )),
    })
}

// ---------------------------------------------------------------------------
// Types

/// Sentinel slot value for record fields other than the one being queried.
const NO_SLOT: u32 = u32::MAX;

#[derive(Clone, Debug)]
enum Ty {
    Var(u32),
    Con(Rc<ConTy>),
    Fun(Rc<FunTy>),
    Tuple(Rc<TupleTy>),
    Unit,
    Record(Rc<RecordTy>),
    /// What the inference could not type. It unifies with anything and joins nothing.
    Unknown,
}

#[derive(Clone, Debug)]
struct ConTy {
    module: Name,
    name: Name,
    args: Vec<Ty>,
    has_vars: bool,
}

#[derive(Clone, Debug)]
struct FunTy {
    param: Ty,
    ret: Ty,
    has_vars: bool,
}

#[derive(Clone, Debug)]
struct TupleTy {
    elems: Vec<Ty>,
    has_vars: bool,
}

#[derive(Clone, Debug)]
struct RecordTy {
    /// Sorted by name
    fields: Vec<Field>,
    /// `None` for a closed record, else a variable or a record that holds the rest
    row: Option<Ty>,
    has_vars: bool,
}

#[derive(Clone, Debug)]
struct Field {
    name: Name,
    ty: Ty,
    slot: u32,
}

impl Ty {
    /// The address of the node a constructed type points to, which a walk
    /// over a type that shares its parts takes to visit each part once
    fn address(&self) -> Option<usize> {
        match self {
            Ty::Con(c) => Some(Rc::as_ptr(c) as usize),
            Ty::Fun(f) => Some(Rc::as_ptr(f) as usize),
            Ty::Tuple(t) => Some(Rc::as_ptr(t) as usize),
            Ty::Record(r) => Some(Rc::as_ptr(r) as usize),
            Ty::Var(_) | Ty::Unit | Ty::Unknown => None,
        }
    }

    fn has_vars(&self) -> bool {
        match self {
            Ty::Var(_) => true,
            Ty::Con(c) => c.has_vars,
            Ty::Fun(f) => f.has_vars,
            Ty::Tuple(t) => t.has_vars,
            Ty::Record(r) => r.has_vars,
            Ty::Unit | Ty::Unknown => false,
        }
    }
}

/// Each alias that was given arguments, by its module, its name and the
/// structural identity of each argument, with its expansion and the arguments
type Expansions = HashMap<(usize, Name, Vec<ArgKey>), (Ty, Vec<Ty>)>;

/// Structural key for an alias argument in `Expansions`. Constructed types
/// (including records, carrying each field's `slot` so target-field slots stay
/// distinct while `NO_SLOT` fields share structurally) compare structurally up
/// to a node budget, falling back to pointer identity beyond the budget.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ArgKey {
    Var(u32),
    Unit,
    Unknown,
    Ptr(usize),
    Con(Name, Name, Vec<ArgKey>),
    Fun(Box<(ArgKey, ArgKey)>),
    Tuple(Vec<ArgKey>),
    Record(Vec<(Name, u32, ArgKey)>, Option<Box<ArgKey>>),
}

/// How many parts of a type a walk over it meets before it remembers them.
/// Most types are small and their parts are met once, and remembering costs
/// more than meeting them again. A type that shares its parts makes a walk
/// long, as the walk meets each part once for each path to it.
const STEPS_BEFORE_REMEMBERING: u32 = 256;

/// The shared parts of a type that a walk over it has met, by address, with
/// what each gave, remembered once the walk is long
struct Met<V> {
    steps: u32,
    by_address: HashMap<usize, V>,
}

/// Pairwise memoization table for structural unification of DAG-shared types,
/// activated only after `STEPS_BEFORE_REMEMBERING` steps so typical unifications
/// pay zero allocation cost.
struct UnifySeen {
    steps: u32,
    pairs: HashMap<(usize, usize), bool>,
}

impl UnifySeen {
    fn new() -> Self {
        UnifySeen {
            steps: 0,
            pairs: HashMap::default(),
        }
    }

    fn step(&mut self) -> bool {
        self.steps += 1;
        self.steps > STEPS_BEFORE_REMEMBERING
    }
}

impl<V> Met<V> {
    fn new() -> Self {
        Met {
            steps: 0,
            by_address: HashMap::default(),
        }
    }

    /// Count a part met, and say whether the walk remembers what it gives
    fn step(&mut self) -> bool {
        self.steps += 1;
        self.steps > STEPS_BEFORE_REMEMBERING
    }
}

/// What tells one argument of an alias from another: variables by number and
/// constructed wrappers (including records, preserving field slot IDs)
/// structurally up to a small node budget so equivalent `List a`, `(a, a)`,
/// and `{ val : a }` arguments share expansions.
fn argument_identity(ty: &Ty) -> ArgKey {
    let mut budget = 64usize;
    argument_identity_bounded(ty, &mut budget)
}

fn argument_identity_bounded(ty: &Ty, budget: &mut usize) -> ArgKey {
    match ty {
        Ty::Var(v) => ArgKey::Var(*v),
        Ty::Unit => ArgKey::Unit,
        Ty::Unknown => ArgKey::Unknown,
        Ty::Record(r) => {
            if *budget == 0 {
                return ArgKey::Ptr(Rc::as_ptr(r) as usize);
            }
            *budget -= 1;
            let fields = r
                .fields
                .iter()
                .map(|f| {
                    (
                        f.name.clone(),
                        f.slot,
                        argument_identity_bounded(&f.ty, budget),
                    )
                })
                .collect();
            let row = r
                .row
                .as_ref()
                .map(|row| Box::new(argument_identity_bounded(row, budget)));
            ArgKey::Record(fields, row)
        }
        Ty::Con(c) => {
            if *budget == 0 {
                return ArgKey::Ptr(Rc::as_ptr(c) as usize);
            }
            *budget -= 1;
            ArgKey::Con(
                c.module.clone(),
                c.name.clone(),
                c.args
                    .iter()
                    .map(|a| argument_identity_bounded(a, budget))
                    .collect(),
            )
        }
        Ty::Fun(f) => {
            if *budget == 0 {
                return ArgKey::Ptr(Rc::as_ptr(f) as usize);
            }
            *budget -= 1;
            ArgKey::Fun(Box::new((
                argument_identity_bounded(&f.param, budget),
                argument_identity_bounded(&f.ret, budget),
            )))
        }
        Ty::Tuple(t) => {
            if *budget == 0 {
                return ArgKey::Ptr(Rc::as_ptr(t) as usize);
            }
            *budget -= 1;
            ArgKey::Tuple(
                t.elems
                    .iter()
                    .map(|e| argument_identity_bounded(e, budget))
                    .collect(),
            )
        }
    }
}

fn fun(param: Ty, ret: Ty) -> Ty {
    let has_vars = param.has_vars() || ret.has_vars();
    Ty::Fun(Rc::new(FunTy {
        param,
        ret,
        has_vars,
    }))
}

fn con_named(module: Name, name: Name, args: Vec<Ty>) -> Ty {
    let has_vars = args.iter().any(Ty::has_vars);
    Ty::Con(Rc::new(ConTy {
        module,
        name,
        args,
        has_vars,
    }))
}

fn con(module: &str, name: &str, args: Vec<Ty>) -> Ty {
    con_named(module.into(), name.into(), args)
}

fn tuple(elems: Vec<Ty>) -> Ty {
    let has_vars = elems.iter().any(Ty::has_vars);
    Ty::Tuple(Rc::new(TupleTy { elems, has_vars }))
}

fn record_sorted(fields: Vec<Field>, row: Option<Ty>) -> Ty {
    let has_vars =
        row.as_ref().is_some_and(Ty::has_vars) || fields.iter().any(|f| f.ty.has_vars());
    Ty::Record(Rc::new(RecordTy {
        fields,
        row,
        has_vars,
    }))
}

fn record(mut fields: Vec<Field>, row: Option<Ty>) -> Ty {
    fields.sort_by(|a, b| a.name.cmp(&b.name));
    record_sorted(fields, row)
}

struct VarCell {
    link: Option<Ty>,
    level: u32,
    rigid: bool,
    name: Option<Name>,
}

#[derive(Clone)]
struct Scheme {
    quantified: Vec<u32>,
    ty: Ty,
    /// Built from something the inference could not fully type
    tainted: bool,
}

impl Scheme {
    fn mono(ty: Ty) -> Self {
        Scheme {
            quantified: Vec::new(),
            ty,
            tainted: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Modules and what they declare

#[derive(Default)]
struct Exposed {
    values: HashSet<Name>,
    /// A type with `true` exposes its variants too
    types: HashMap<Name, bool>,
    operators: HashSet<Name>,
}

enum Exposing {
    All,
    Some(Exposed),
}

struct Import {
    module: Name,
    alias: Option<Name>,
    exposing: Exposing,
}

struct Operator {
    value: Name,
    precedence: u32,
    right: bool,
}

struct ValueSpans {
    declaration: Option<DeclSpan>,
    annotation: Option<DeclSpan>,
}

/// Top-level declaration index of a module, storing byte spans rather than
/// `tree_sitter::Node` handles so no syntax trees need to remain in memory.
struct ModuleBody {
    aliases: HashMap<Name, DeclSpan>,
    unions: HashMap<Name, DeclSpan>,
    /// Each variant with the name of its type
    variants: HashMap<Name, Name>,
    values: HashMap<Name, ValueSpans>,
    operators: HashMap<Name, Operator>,
    record_aliases: HashSet<Name>,
    entries: Vec<DeclEntry>,
    /// Top-level error or unclassifiable spans seen in tree-sitter fallback.
    error_spans: Vec<DeclSpan>,
}

/// Slice + coordinate translation context for a single parsed declaration.
/// Prefix prepended when a standalone declaration slice fails to parse cleanly
/// (for instance, a top-level function named `effect`, which tree-sitter-elm
/// treats as `effect module` at the start of a file).
const SLICE_PREFIX: &str = "module M exposing (..)\n\n";
const SLICE_PREFIX_LINES: u32 = 2;

#[derive(Clone, Copy)]
pub(crate) struct DeclCtx<'a> {
    pub(crate) source: &'a str,
    byte_offset: usize,
    line_offset: u32,
    col_offset: u32,
    prefix_bytes: usize,
    prefix_lines: u32,
}

impl<'a> DeclCtx<'a> {
    #[inline]
    pub(crate) fn range_of(&self, node: Node) -> Range {
        self.translate_points(node.start_position(), node.end_position())
    }

    #[inline]
    pub(crate) fn translate_points(&self, start: tree_sitter::Point, end: tree_sitter::Point) -> Range {
        let start_row = (start.row as u32).saturating_sub(self.prefix_lines);
        let end_row = (end.row as u32).saturating_sub(self.prefix_lines);
        let start_col = if start_row == 0 {
            self.col_offset + start.column as u32
        } else {
            start.column as u32
        };
        let end_col = if end_row == 0 {
            self.col_offset + end.column as u32
        } else {
            end.column as u32
        };
        Range {
            start: Position::new(self.line_offset + start_row, start_col),
            end: Position::new(self.line_offset + end_row, end_col),
        }
    }

    /// Translate a real file `Position` into a `tree_sitter::Point` inside this slice.
    #[inline]
    pub(crate) fn point_for(&self, pos: Position) -> Option<tree_sitter::Point> {
        let rel_line = pos.line.checked_sub(self.line_offset)?;
        let col = if rel_line == 0 {
            pos.character.checked_sub(self.col_offset)?
        } else {
            pos.character
        };
        Some(tree_sitter::Point::new(
            (rel_line + self.prefix_lines) as usize,
            col as usize,
        ))
    }

    #[inline]
    fn byte_start(&self, node: Node) -> usize {
        self.byte_offset + node.start_byte().saturating_sub(self.prefix_bytes)
    }

    #[inline]
    fn place(&self, module: usize, node: Node) -> Place {
        Place {
            module,
            range: self.range_of(node),
            byte_start: self.byte_offset + node.start_byte().saturating_sub(self.prefix_bytes),
            byte_end: self.byte_offset + node.end_byte().saturating_sub(self.prefix_bytes),
        }
    }
}

/// Temporary syntax tree for either a pre-parsed full file, a single declaration
/// slice, or a declaration slice reparsed after a synthetic module header.
pub(crate) enum DeclTree {
    Shared(Arc<Tree>),
    Owned(Tree),
    Prefixed(Tree, String),
}

impl DeclTree {
    pub(crate) fn ctx<'a>(&'a self, full_source: &'a str, span: DeclSpan) -> DeclCtx<'a> {
        match self {
            DeclTree::Shared(_) => DeclCtx {
                source: full_source,
                byte_offset: 0,
                line_offset: 0,
                col_offset: 0,
                prefix_bytes: 0,
                prefix_lines: 0,
            },
            DeclTree::Owned(_) => DeclCtx {
                source: full_source
                    .get(span.start_byte..span.end_byte)
                    .unwrap_or(""),
                byte_offset: span.start_byte,
                line_offset: span.start_line,
                col_offset: span.start_col,
                prefix_bytes: 0,
                prefix_lines: 0,
            },
            DeclTree::Prefixed(_, prefixed) => DeclCtx {
                source: prefixed.as_str(),
                byte_offset: span.start_byte,
                line_offset: span.start_line,
                col_offset: span.start_col,
                prefix_bytes: SLICE_PREFIX.len(),
                prefix_lines: SLICE_PREFIX_LINES,
            },
        }
    }

    pub(crate) fn root_node(&self) -> Node<'_> {
        match self {
            DeclTree::Shared(tree) => tree.root_node(),
            DeclTree::Owned(tree) => tree.root_node(),
            DeclTree::Prefixed(tree, _) => tree.root_node(),
        }
    }

    fn decl_node(&self, span: DeclSpan) -> Option<Node<'_>> {
        match self {
            DeclTree::Shared(tree) => find_top_level_decl(tree.root_node(), span.start_byte),
            DeclTree::Owned(tree) => first_decl_node(tree.root_node(), false),
            DeclTree::Prefixed(tree, _) => first_decl_node(tree.root_node(), true),
        }
    }
}

/// Expected tree-sitter node kinds for a scanned `DeclKind`.
pub(crate) fn expected_kinds_for(kind: DeclKind) -> &'static [&'static str] {
    match kind {
        DeclKind::TypeAlias => &["type_alias_declaration"],
        DeclKind::Type => &["type_declaration"],
        DeclKind::TypeAnnotation => &["type_annotation"],
        DeclKind::PortAnnotation => &["port_annotation"],
        DeclKind::Value => &["value_declaration"],
    }
}

/// First non-comment named child of a parsed declaration slice (skipping the
/// synthetic `module_declaration` when `skip_module` is true).
fn first_decl_node(root: Node<'_>, skip_module: bool) -> Option<Node<'_>> {
    let mut cursor = root.walk();
    let found = root
        .named_children(&mut cursor)
        .find(|child| !is_comment(*child) && (!skip_module || child.kind() != "module_declaration"));
    found
}

/// True only when a standalone declaration slice parsed without any syntax
/// error, contains exactly one top-level declaration of `expected_kinds`, and
/// has no unexpected trailing siblings.
fn is_clean_slice_root(root: Node<'_>, skip_module: bool, expected_kinds: &[&str]) -> bool {
    if root.has_error() {
        return false;
    }
    let mut cursor = root.walk();
    let mut found = false;
    for child in root.named_children(&mut cursor) {
        if is_comment(child) {
            continue;
        }
        if skip_module && child.kind() == "module_declaration" {
            continue;
        }
        if found || child.has_error() || !expected_kinds.contains(&child.kind()) {
            return false;
        }
        found = true;
    }
    found
}

/// Locate the top-level declaration node starting at exact byte `start_byte`
/// using tree-sitter's native byte seek.
fn find_top_level_decl(root: Node<'_>, start_byte: usize) -> Option<Node<'_>> {
    let mut cursor = root.walk();
    cursor.goto_first_child_for_byte(start_byte)?;
    loop {
        let child = cursor.node();
        if child.is_named() && !is_comment(child) {
            if child.start_byte() == start_byte {
                return Some(child);
            }
            if child.start_byte() > start_byte {
                return None;
            }
        }
        if !cursor.goto_next_sibling() {
            return None;
        }
    }
}

/// Parse one declaration slice into a `(DeclTree, is_clean)` pair, retrying
/// with a synthetic module header when the slice does not parse cleanly as one
/// of `expected_kinds` (e.g. a top-level function named `effect`).
pub(crate) fn parse_decl_span(
    full_source: &str,
    span: DeclSpan,
    expected_kinds: &[&str],
) -> Option<(DeclTree, bool)> {
    let slice = full_source.get(span.start_byte..span.end_byte)?;
    let tree = ElmParser::new().parse(slice)?;
    if is_clean_slice_root(tree.root_node(), false, expected_kinds) {
        return Some((DeclTree::Owned(tree), true));
    }
    let prefixed = format!("{SLICE_PREFIX}{slice}");
    if let Some(ptree) = ElmParser::new().parse(&prefixed) {
        if is_clean_slice_root(ptree.root_node(), true, expected_kinds) {
            return Some((DeclTree::Prefixed(ptree, prefixed), true));
        }
        if first_decl_node(ptree.root_node(), true)
            .is_some_and(|n| !n.is_error() && expected_kinds.contains(&n.kind()))
        {
            return Some((DeclTree::Prefixed(ptree, prefixed), false));
        }
    }
    Some((DeclTree::Owned(tree), false))
}

/// The words that a module's code spells, a word being a longest run of
/// letters, digits and underscores, so that looking for a name in a module
/// does not read its whole text again. These lists answer for any name made of
/// such characters alone what `code_names` does.
struct Words<'t> {
    source: &'t str,
    /// The words of the whole text, sorted, each once
    all: Vec<Span>,
    /// The top-level declarations, in the order of the text
    declarations: Vec<DeclEntry>,
    /// Each word of each declaration with the place of the declaration in
    /// `declarations`, sorted, each pair once
    by_word: Vec<(Span, u32)>,
}

/// Where a word lies in the text, which takes half the room of a `&str`
#[derive(Clone, Copy)]
struct Span {
    start: u32,
    end: u32,
}

impl<'t> Words<'t> {
    fn read(source: &'t str, declarations: Vec<DeclEntry>) -> Self {
        // The whole text, and the declarations, which make up most of it
        count_work!("text read", 2 * source.len());
        // Sorted as words, which compares faster than places in the text,
        // and then kept as places
        let span = |word: &str| {
            let start = place_in(source, word);
            Span {
                start: start as u32,
                end: (start + word.len()) as u32,
            }
        };
        let mut by_word: Vec<(&str, u32)> = declarations
            .iter()
            .enumerate()
            .flat_map(|(index, entry)| {
                let slice = source
                    .get(entry.span.start_byte..entry.span.end_byte)
                    .unwrap_or("");
                let words = code_of(slice).into_iter().flat_map(words);
                words.map(move |w| (w, index as u32))
            })
            .collect();
        by_word.sort_unstable();
        by_word.dedup();
        let by_word = by_word.into_iter().map(|(w, i)| (span(w), i)).collect();
        let mut all: Vec<&str> = code_of(source).into_iter().flat_map(words).collect();
        all.sort_unstable();
        all.dedup();
        let all = all.into_iter().map(span).collect();
        Words {
            source,
            all,
            declarations,
            by_word,
        }
    }

    fn word(&self, at: Span) -> &'t str {
        &self.source[at.start as usize..at.end as usize]
    }

    fn has(&self, word: &str) -> bool {
        count_work!("word lookup", 1);
        self.all
            .binary_search_by(|at| self.word(*at).cmp(word))
            .is_ok()
    }

    /// The words of the whole text, sorted, each once
    fn all(&self) -> impl Iterator<Item = &'t str> + '_ {
        self.all.iter().map(|at| self.word(*at))
    }

    /// The declarations that spell the word, in the order of the text
    fn declarations_spelling(&self, word: &str) -> Vec<DeclEntry> {
        let first = self
            .by_word
            .partition_point(|(at, _)| self.word(*at) < word);
        self.by_word[first..]
            .iter()
            .take_while(|(at, _)| self.word(*at) == word)
            .map(|&(_, index)| self.declarations[index as usize].clone())
            .collect()
    }
}

/// How many times a module's text is read for a name before its words are
/// gathered. Most modules are looked at once or twice, and reading the text
/// is cheaper than gathering its words, but a module that the helpers of a
/// shared module make the inference look at for each of their names would be
/// read once per helper.
const READS_BEFORE_WORDS: u32 = 4;

/// How many watched names of one module make `spellers_of_many` read its
/// importers by their words rather than look each name up in each of them
const MANY_WATCHED: usize = 16;

/// Whether a name is a word, which `Words` can then look up
fn is_word(name: &str) -> bool {
    !name.is_empty() && name.chars().all(is_ident_char)
}

pub(crate) fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The longest runs of letters, digits and underscores of a text
pub(crate) fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !is_ident_char(c))
        .filter(|word| !word.is_empty())
}

enum ModuleSource<'t> {
    Project {
        source: &'t str,
        source_arc: Option<&'t Arc<str>>,
    },
    Package {
        idx: usize,
    },
}

struct ModuleHeader {
    exposing: Exposing,
    imports: Vec<Import>,
}

struct Module<'t> {
    name: Name,
    /// The uri of a module of the project, `None` for one of a package
    uri: Option<&'t str>,
    /// The package of a package module, by its place in the list of packages
    package: Option<usize>,
    source_kind: ModuleSource<'t>,
    store: &'t LazyStore<'t>,
    /// Module exposing list and imports, populated without tree-sitter for project modules
    /// and lazily on first access for package modules.
    header: OnceCell<ModuleHeader>,
    /// Lazily populated top-level declaration spans (no retained syntax trees)
    body: OnceCell<ModuleBody>,
    /// The words of the text, gathered once the text has been read for
    /// names often enough
    words: OnceCell<Words<'t>>,
    /// How many times the text has been read for a name
    reads: Cell<u32>,
}

pub(crate) fn text<'s>(node: Node, source: &'s str) -> &'s str {
    &source[node.byte_range()]
}

/// Cached integer tree-sitter node kind IDs and field IDs for the Elm grammar,
/// avoiding string comparisons (`memcmp`/`strncmp`) on every AST node.
struct ElmIds {
    k_line_comment: u16,
    k_block_comment: u16,
    k_lower_case_identifier: u16,
    k_upper_case_qid: u16,
    k_operator: u16,
    k_operator_identifier: u16,
    k_value_expr: u16,
    k_function_call_expr: u16,
    k_bin_op_expr: u16,
    k_field_access_expr: u16,
    k_field_accessor_function_expr: u16,
    k_record_expr: u16,
    k_list_expr: u16,
    k_tuple_expr: u16,
    k_parenthesized_expr: u16,
    k_anonymous_function_expr: u16,
    k_if_else_expr: u16,
    k_case_of_expr: u16,
    k_let_in_expr: u16,
    k_negate_expr: u16,
    k_number_constant_expr: u16,
    k_string_constant_expr: u16,
    k_char_constant_expr: u16,
    k_unit_expr: u16,
    k_operator_as_function_expr: u16,
    k_type_expression: u16,
    k_type_ref: u16,
    k_type_variable: u16,
    k_record_type: u16,
    k_tuple_type: u16,
    f_name: u16,
    f_target: u16,
    f_arg: u16,
    f_field: u16,
    f_expression: u16,
    f_base_record: u16,
    f_expr_list: u16,
    f_expr: u16,
    f_param: u16,
    f_branch: u16,
    f_pattern: u16,
    f_operator: u16,
    f_part: u16,
    f_field_type: u16,
    f_type_expression: u16,
    f_unit_expr: u16,
}

#[inline]
fn elm_ids() -> &'static ElmIds {
    static IDS: OnceLock<ElmIds> = OnceLock::new();
    IDS.get_or_init(|| {
        let lang: tree_sitter::Language = tree_sitter_elm::LANGUAGE.into();
        let k = |s: &str| lang.id_for_node_kind(s, true);
        let f = |s: &str| lang.field_id_for_name(s).map_or(0, |id| id.get());
        ElmIds {
            k_line_comment: k("line_comment"),
            k_block_comment: k("block_comment"),
            k_lower_case_identifier: k("lower_case_identifier"),
            k_upper_case_qid: k("upper_case_qid"),
            k_operator: k("operator"),
            k_operator_identifier: k("operator_identifier"),
            k_value_expr: k("value_expr"),
            k_function_call_expr: k("function_call_expr"),
            k_bin_op_expr: k("bin_op_expr"),
            k_field_access_expr: k("field_access_expr"),
            k_field_accessor_function_expr: k("field_accessor_function_expr"),
            k_record_expr: k("record_expr"),
            k_list_expr: k("list_expr"),
            k_tuple_expr: k("tuple_expr"),
            k_parenthesized_expr: k("parenthesized_expr"),
            k_anonymous_function_expr: k("anonymous_function_expr"),
            k_if_else_expr: k("if_else_expr"),
            k_case_of_expr: k("case_of_expr"),
            k_let_in_expr: k("let_in_expr"),
            k_negate_expr: k("negate_expr"),
            k_number_constant_expr: k("number_constant_expr"),
            k_string_constant_expr: k("string_constant_expr"),
            k_char_constant_expr: k("char_constant_expr"),
            k_unit_expr: k("unit_expr"),
            k_operator_as_function_expr: k("operator_as_function_expr"),
            k_type_expression: k("type_expression"),
            k_type_ref: k("type_ref"),
            k_type_variable: k("type_variable"),
            k_record_type: k("record_type"),
            k_tuple_type: k("tuple_type"),
            f_name: f("name"),
            f_target: f("target"),
            f_arg: f("arg"),
            f_field: f("field"),
            f_expression: f("expression"),
            f_base_record: f("baseRecord"),
            f_expr_list: f("exprList"),
            f_expr: f("expr"),
            f_param: f("param"),
            f_branch: f("branch"),
            f_pattern: f("pattern"),
            f_operator: f("operator"),
            f_part: f("part"),
            f_field_type: f("fieldType"),
            f_type_expression: f("typeExpression"),
            f_unit_expr: f("unitExpr"),
        }
    })
}

#[inline]
fn is_comment(node: Node) -> bool {
    let id = node.kind_id();
    let ids = elm_ids();
    id == ids.k_line_comment || id == ids.k_block_comment
}

#[inline]
fn child_of_kind_id<'t>(node: Node<'t>, kind_id: u16) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if child.kind_id() == kind_id {
                return Some(child);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    None
}

#[inline]
fn last_child_of_kind_id<'t>(node: Node<'t>, kind_id: u16) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    let mut found = None;
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if child.kind_id() == kind_id {
                found = Some(child);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    found
}

#[inline]
fn for_each_field_child<'t>(node: Node<'t>, field_id: u16, mut f: impl FnMut(Node<'t>)) {
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            if cursor.field_id().map(|id| id.get()) == Some(field_id) {
                let child = cursor.node();
                if child.is_named() && !is_comment(child) {
                    f(child);
                }
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

#[inline]
fn for_each_named_child<'t>(node: Node<'t>, mut f: impl FnMut(Node<'t>)) {
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if child.is_named() && !is_comment(child) {
                f(child);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

fn named_children(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !is_comment(*child))
        .collect()
}

fn field_children<'t>(node: Node<'t>, field: &str) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    node.children_by_field_name(field, &mut cursor)
        .filter(|child| child.is_named() && !is_comment(*child))
        .collect()
}

fn read_exposing(list: Node, source: &str) -> Exposing {
    let mut exposed = Exposed::default();
    for child in named_children(list) {
        match child.kind() {
            "double_dot" => return Exposing::All,
            "exposed_value" => {
                exposed.values.insert(text(child, source).into());
            }
            "exposed_type" => {
                if let Some(name) = child_of_kind(child, "upper_case_identifier") {
                    let with_variants =
                        child_of_kind(child, "exposed_union_constructors").is_some();
                    exposed
                        .types
                        .insert(text(name, source).into(), with_variants);
                }
            }
            "exposed_operator" => {
                if let Some(op) = child.child_by_field_name("operator") {
                    exposed.operators.insert(text(op, source).into());
                }
            }
            _ => {}
        }
    }
    Exposing::Some(exposed)
}

/// The imports that every module of an application has without asking
fn default_imports() -> Vec<Import> {
    let some = |values: &[&str], types: &[(&str, bool)], operators: &[&str]| {
        Exposing::Some(Exposed {
            values: values.iter().map(|v| (*v).into()).collect(),
            types: types.iter().map(|(t, all)| ((*t).into(), *all)).collect(),
            operators: operators.iter().map(|o| (*o).into()).collect(),
        })
    };
    let import = |module: &str, alias: Option<&str>, exposing| Import {
        module: module.into(),
        alias: alias.map(Into::into),
        exposing,
    };
    vec![
        import("Basics", None, Exposing::All),
        import("List", None, some(&[], &[("List", false)], &["::"])),
        import("Maybe", None, some(&[], &[("Maybe", true)], &[])),
        import("Result", None, some(&[], &[("Result", true)], &[])),
        import("String", None, some(&[], &[("String", false)], &[])),
        import("Char", None, some(&[], &[("Char", false)], &[])),
        import("Tuple", None, some(&[], &[], &[])),
        import("Debug", None, some(&[], &[], &[])),
        import("Platform", None, some(&[], &[("Program", false)], &[])),
        import(
            "Platform.Cmd",
            Some("Cmd"),
            some(&[], &[("Cmd", false)], &[]),
        ),
        import(
            "Platform.Sub",
            Some("Sub"),
            some(&[], &[("Sub", false)], &[]),
        ),
    ]
}

fn convert_header_exposing(exp: HeaderExposing) -> Exposing {
    match exp {
        HeaderExposing::All => Exposing::All,
        HeaderExposing::Some {
            values,
            types,
            operators,
        } => Exposing::Some(Exposed {
            values: values.into_iter().map(Name::from).collect(),
            types: types.into_iter().map(|(t, w)| (Name::from(t), w)).collect(),
            operators: operators.into_iter().map(Name::from).collect(),
        }),
    }
}

fn read_header_from_root(root: Node, source: &str) -> Option<(Name, ModuleHeader)> {
    let mut declaration = None;
    let mut own_imports = Vec::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        match child.kind() {
            "line_comment" | "block_comment" => continue,
            "module_declaration" => {
                if declaration.is_none() {
                    declaration = Some(child);
                }
            }
            "import_clause" => {
                let Some(module_name) = child.child_by_field_name("moduleName") else {
                    continue;
                };
                let alias = child
                    .child_by_field_name("asClause")
                    .and_then(|clause| clause.child_by_field_name("name"))
                    .map(|alias| text(alias, source).into());
                let exposing = child
                    .child_by_field_name("exposing")
                    .map(|list| read_exposing(list, source))
                    .unwrap_or(Exposing::Some(Exposed::default()));
                own_imports.push(Import {
                    module: text(module_name, source).into(),
                    alias,
                    exposing,
                });
            }
            _ => break,
        }
    }
    let declaration = declaration?;
    let name: Name = text(declaration.child_by_field_name("name")?, source).into();
    let exposing = declaration
        .child_by_field_name("exposing")
        .map(|list| read_exposing(list, source))
        .unwrap_or(Exposing::Some(Exposed::default()));
    let mut imports = default_imports();
    imports.extend(own_imports);
    Some((name, ModuleHeader { exposing, imports }))
}

fn header_from_scanned(scanned: crate::elm_scan::ScannedHeader) -> (Name, ModuleHeader) {
    let mut imports = default_imports();
    for imp in scanned.imports {
        imports.push(Import {
            module: Name::from(imp.module),
            alias: imp.alias.map(Name::from),
            exposing: convert_header_exposing(imp.exposing),
        });
    }
    (
        Name::from(scanned.module_name),
        ModuleHeader {
            exposing: convert_header_exposing(scanned.exposing),
            imports,
        },
    )
}

impl<'t> Module<'t> {
    /// Construct a project module from its fast-scanned header without parsing its body.
    fn project(
        uri: &'t str,
        source: &'t str,
        source_arc: Option<&'t Arc<str>>,
        store: &'t LazyStore<'t>,
    ) -> Option<Self> {
        let (name, header) = if let Some(scanned) = scan_elm_header(source) {
            header_from_scanned(scanned)
        } else {
            let tree = ElmParser::new().parse(source)?;
            read_header_from_root(tree.root_node(), source)?
        };
        let header_cell = OnceCell::new();
        let _ = header_cell.set(header);
        Some(Module {
            name,
            uri: Some(uri),
            package: None,
            source_kind: ModuleSource::Project { source, source_arc },
            store,
            header: header_cell,
            body: OnceCell::new(),
            words: OnceCell::new(),
            reads: Cell::new(0),
        })
    }

    /// Construct a lazy package module entry without reading or parsing its file.
    fn package(idx: usize, package: usize, name: Name, store: &'t LazyStore<'t>) -> Self {
        Module {
            name,
            uri: None,
            package: Some(package),
            source_kind: ModuleSource::Package { idx },
            store,
            header: OnceCell::new(),
            body: OnceCell::new(),
            words: OnceCell::new(),
            reads: Cell::new(0),
        }
    }

    #[inline]
    fn source_arc(&self) -> Option<&'t Arc<str>> {
        match self.source_kind {
            ModuleSource::Project { source_arc, .. } => source_arc,
            ModuleSource::Package { .. } => None,
        }
    }

    #[inline]
    fn source(&self) -> &'t str {
        match self.source_kind {
            ModuleSource::Project { source, .. } => source,
            ModuleSource::Package { idx } => self
                .store
                .package_source(idx)
                .unwrap_or(""),
        }
    }

    fn header(&self) -> &ModuleHeader {
        self.header.get_or_init(|| {
            let source = self.source();
            if let Some(scanned) = scan_elm_header(source) {
                return header_from_scanned(scanned).1;
            }
            if let Some(tree) = ElmParser::new().parse(source) {
                if let Some((_, header)) = read_header_from_root(tree.root_node(), source) {
                    return header;
                }
            }
            ModuleHeader {
                exposing: Exposing::Some(Exposed::default()),
                imports: default_imports(),
            }
        })
    }

    #[inline]
    fn imports(&self) -> &[Import] {
        &self.header().imports
    }

    #[inline]
    fn exposing(&self) -> &Exposing {
        &self.header().exposing
    }

    /// The words of the module's text, once it has been read for names
    /// `READS_BEFORE_WORDS` times, for a name that is a word
    fn words_for(&self, name: &str) -> Option<&Words<'t>> {
        if !is_word(name) {
            return None;
        }
        if let Some(words) = self.words.get() {
            return Some(words);
        }
        if self.reads.get() < READS_BEFORE_WORDS {
            self.reads.set(self.reads.get() + 1);
            return None;
        }
        Some(self.words_now())
    }

    /// The words of the module's text, gathered now if they were not yet
    fn words_now(&self) -> &Words<'t> {
        self.words
            .get_or_init(|| Words::read(self.source(), self.body().entries.clone()))
    }

    /// Whether the module's code spells `name` as a word of its own (for
    /// identifiers) or its text as a substring (for operator tokens like `<.>`
    /// that may sit adjacent to identifiers without whitespace, e.g. `u<.>v`).
    fn spells(&self, name: &str) -> bool {
        match self.words_for(name) {
            Some(words) => words.has(name),
            None if is_word(name) => code_names(self.source(), name),
            None => {
                count_work!("text read", self.source().len());
                self.source().contains(name)
            }
        }
    }

    /// The top-level declarations that spell `name` (a word of their code for
    /// identifiers, a substring for operator tokens), in source order.
    fn declarations_spelling(&self, name: &str) -> Vec<DeclEntry> {
        match self.words_for(name) {
            Some(words) => words.declarations_spelling(name),
            None => {
                let source = self.source();
                let word = is_word(name);
                self.body()
                    .entries
                    .iter()
                    .filter(|entry| {
                        let slice = source
                            .get(entry.span.start_byte..entry.span.end_byte)
                            .unwrap_or("");
                        if word {
                            code_names(slice, name)
                        } else {
                            count_work!("text read", slice.len());
                            slice.contains(name)
                        }
                    })
                    .cloned()
                    .collect()
            }
        }
    }

    fn body(&self) -> &ModuleBody {
        self.body.get_or_init(|| build_module_body(self.source()))
    }

    /// Whether the module declares an alias of a closed record by this name.
    fn is_record_alias(&self, name: &str) -> bool {
        self.body().record_aliases.contains(name)
    }

    fn exports_value(&self, name: &str) -> bool {
        self.body().values.contains_key(name)
            && match self.exposing() {
                Exposing::All => true,
                Exposing::Some(exposed) => exposed.values.contains(name),
            }
    }

    fn exports_type(&self, name: &str) -> bool {
        let body = self.body();
        (body.aliases.contains_key(name) || body.unions.contains_key(name))
            && match self.exposing() {
                Exposing::All => true,
                Exposing::Some(exposed) => exposed.types.contains_key(name),
            }
    }

    fn exports_operator(&self, op: &str) -> bool {
        self.body().operators.contains_key(op)
            && match self.exposing() {
                Exposing::All => true,
                Exposing::Some(exposed) => exposed.operators.contains(op),
            }
    }

    fn exports_variant(&self, name: &str) -> bool {
        self.body()
            .variants
            .get(name)
            .is_some_and(|ty| match self.exposing() {
                Exposing::All => true,
                Exposing::Some(exposed) => exposed.types.get(ty) == Some(&true),
            })
    }
}

/// Build `ModuleBody` from source text using the fast scanner, falling back to
/// a one-shot temporary tree-sitter parse (immediately dropped) if the file has
/// unusual or malformed syntax.
fn build_module_body(source: &str) -> ModuleBody {
    let mut aliases = HashMap::default();
    let mut unions = HashMap::default();
    let mut variants = HashMap::default();
    let mut values: HashMap<Name, ValueSpans> = HashMap::default();
    let mut operators = HashMap::default();
    let mut record_aliases = HashSet::default();

    if let Some(scanned) = scan_elm_decls(source) {
        for (variant, ty) in scanned.variants {
            variants.insert(Name::from(variant), Name::from(ty));
        }
        for op in scanned.operators {
            operators.insert(
                Name::from(op.op),
                Operator {
                    value: Name::from(op.value),
                    precedence: op.precedence,
                    right: op.right,
                },
            );
        }
        for ra in scanned.record_aliases {
            record_aliases.insert(Name::from(ra));
        }
        for entry in &scanned.entries {
            let name = Name::from(entry.name.as_str());
            match entry.kind {
                DeclKind::TypeAlias => {
                    aliases.insert(name, entry.span);
                }
                DeclKind::Type => {
                    unions.insert(name, entry.span);
                }
                DeclKind::TypeAnnotation | DeclKind::PortAnnotation => {
                    values
                        .entry(name)
                        .or_insert(ValueSpans {
                            declaration: None,
                            annotation: None,
                        })
                        .annotation = Some(entry.span);
                }
                DeclKind::Value => {
                    values
                        .entry(name)
                        .or_insert(ValueSpans {
                            declaration: None,
                            annotation: None,
                        })
                        .declaration = Some(entry.span);
                }
            }
        }
        return ModuleBody {
            aliases,
            unions,
            variants,
            values,
            operators,
            record_aliases,
            entries: scanned.entries,
            error_spans: Vec::new(),
        };
    }

    // Fallback: parse once with tree-sitter, record declaration byte spans, then drop the tree.
    let mut entries = Vec::new();
    let mut error_spans = Vec::new();
    let Some(tree) = ElmParser::new().parse(source) else {
        return ModuleBody {
            aliases,
            unions,
            variants,
            values,
            operators,
            record_aliases,
            entries,
            error_spans,
        };
    };
    let root = tree.root_node();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        let span = DeclSpan {
            start_byte: child.start_byte(),
            end_byte: child.end_byte(),
            start_line: child.start_position().row as u32,
            start_col: child.start_position().column as u32,
        };
        match child.kind() {
            "type_alias_declaration" => {
                if let Some(name) = child.child_by_field_name("name") {
                    let s = text(name, source);
                    let n: Name = s.into();
                    if is_closed_record_alias(child) {
                        record_aliases.insert(n.clone());
                    }
                    aliases.insert(n, span);
                    entries.push(DeclEntry {
                        kind: DeclKind::TypeAlias,
                        name: s.to_string(),
                        span,
                    });
                } else if child.has_error() {
                    error_spans.push(span);
                }
            }
            "type_declaration" => {
                if let Some(name) = child.child_by_field_name("name") {
                    let s = text(name, source);
                    let type_name: Name = s.into();
                    for variant in field_children(child, "unionVariant") {
                        if let Some(variant_name) = variant.child_by_field_name("name") {
                            variants.insert(text(variant_name, source).into(), type_name.clone());
                        }
                    }
                    unions.insert(type_name, span);
                    entries.push(DeclEntry {
                        kind: DeclKind::Type,
                        name: s.to_string(),
                        span,
                    });
                } else if child.has_error() {
                    error_spans.push(span);
                }
            }
            "type_annotation" | "port_annotation" => {
                if let Some(name) = child.child_by_field_name("name") {
                    let s = text(name, source);
                    let kind = if child.kind() == "port_annotation" {
                        DeclKind::PortAnnotation
                    } else {
                        DeclKind::TypeAnnotation
                    };
                    values
                        .entry(s.into())
                        .or_insert(ValueSpans {
                            declaration: None,
                            annotation: None,
                        })
                        .annotation = Some(span);
                    entries.push(DeclEntry {
                        kind,
                        name: s.to_string(),
                        span,
                    });
                } else if child.has_error() {
                    error_spans.push(span);
                }
            }
            "infix_declaration" => {
                let field = |name| child.child_by_field_name(name).map(|n| text(n, source));
                if let (Some(op), Some(value)) =
                    (field("operator"), child_of_kind(child, "value_expr"))
                {
                    operators.insert(
                        op.into(),
                        Operator {
                            value: text(value, source).into(),
                            precedence: field("precedence")
                                .and_then(|p| p.parse().ok())
                                .unwrap_or(9),
                            right: field("associativity") == Some("right"),
                        },
                    );
                } else if child.has_error() {
                    error_spans.push(span);
                }
            }
            "value_declaration" => {
                if let Some(name) = declared_name(child, source) {
                    values
                        .entry(name.into())
                        .or_insert(ValueSpans {
                            declaration: None,
                            annotation: None,
                        })
                        .declaration = Some(span);
                    entries.push(DeclEntry {
                        kind: DeclKind::Value,
                        name: name.to_string(),
                        span,
                    });
                } else if child.has_error() {
                    error_spans.push(span);
                }
            }
            "ERROR" => {
                error_spans.push(span);
            }
            _ => {
                if child.has_error() {
                    error_spans.push(span);
                }
            }
        }
    }
    ModuleBody {
        aliases,
        unions,
        variants,
        values,
        operators,
        record_aliases,
        entries,
        error_spans,
    }
}

/// The name that a value declaration gives, `f` in `f x = ...`
fn declared_name<'s>(declaration: Node, source: &'s str) -> Option<&'s str> {
    let left = declaration.child_by_field_name("functionDeclarationLeft")?;
    let name = child_of_kind(left, "lower_case_identifier")?;
    Some(text(name, source))
}

impl Import {
    fn exposes_value(&self, name: &str) -> bool {
        match &self.exposing {
            Exposing::All => true,
            Exposing::Some(exposed) => exposed.values.contains(name),
        }
    }

    fn exposes_type(&self, name: &str) -> bool {
        match &self.exposing {
            Exposing::All => true,
            Exposing::Some(exposed) => exposed.types.contains_key(name),
        }
    }

    fn exposes_variants_of(&self, ty: &str) -> bool {
        match &self.exposing {
            Exposing::All => true,
            Exposing::Some(exposed) => exposed.types.get(ty) == Some(&true),
        }
    }

    fn exposes_operator(&self, op: &str) -> bool {
        match &self.exposing {
            Exposing::All => true,
            Exposing::Some(exposed) => exposed.operators.contains(op),
        }
    }

    /// An alias takes the place of the module's name, so `import Dict as D`
    /// leaves `Dict.empty` to whatever answers to `Dict` besides it
    fn answers_to(&self, qualifier: &str) -> bool {
        match &self.alias {
            Some(alias) => &**alias == qualifier,
            None => &*self.module == qualifier,
        }
    }
}

// ---------------------------------------------------------------------------
// Lazy source storage for project and package modules (zero retained Trees)

/// Holds lazy stripped source text for Elm packages and references to project
/// sources. No `tree_sitter::Tree` is retained across declarations.
struct LazyStore<'a> {
    project: &'a [SourceModule<'a>],
    package_entries: Vec<(usize, Name, PathBuf)>,
    package_sources: Vec<OnceCell<Option<Arc<String>>>>,
    cache: Option<&'a PackageCache>,
    tree_cache: Option<&'a Mutex<TreeCache>>,
}

impl<'a> LazyStore<'a> {
    fn new(
        project: &'a [SourceModule<'a>],
        package_dirs: &[PathBuf],
        cache: Option<&'a PackageCache>,
        tree_cache: Option<&'a Mutex<TreeCache>>,
    ) -> Self {
        let mut package_entries = Vec::new();
        for (package, dir) in package_dirs.iter().enumerate() {
            let cached_entries = cache.and_then(|c| c.dir_index.lock().ok()?.get(dir).cloned());
            let entries = match cached_entries {
                Some(entries) => entries,
                None => {
                    let src = dir.join("src");
                    let mut list = Vec::new();
                    for entry in walkdir::WalkDir::new(&src)
                        .sort_by_file_name()
                        .into_iter()
                        .filter_map(Result::ok)
                    {
                        let path = entry.path();
                        if path.extension().is_some_and(|e| e == "elm") {
                            if let Ok(below) = path.with_extension("").strip_prefix(&src) {
                                let name: Vec<String> = below
                                    .components()
                                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                                    .collect();
                                list.push((name.join("."), path.to_path_buf()));
                            }
                        }
                    }
                    if let Some(c) = cache {
                        if let Ok(mut guard) = c.dir_index.lock() {
                            guard.insert(dir.clone(), list.clone());
                        }
                    }
                    list
                }
            };
            for (name, path) in entries {
                package_entries.push((package, Name::from(name), path));
            }
        }
        let package_sources = (0..package_entries.len())
            .map(|_| OnceCell::new())
            .collect();
        LazyStore {
            project,
            package_entries,
            package_sources,
            cache,
            tree_cache,
        }
    }

    fn package_source(&self, idx: usize) -> Option<&str> {
        self.package_sources[idx]
            .get_or_init(|| {
                let path = &self.package_entries[idx].2;
                if let Some(entry) = self
                    .cache
                    .and_then(|c| c.files.lock().ok()?.get(path).cloned())
                {
                    return Some(entry);
                }
                let raw = std::fs::read_to_string(path).ok()?;
                let stripped = Arc::new(strip_annotated_package_bodies(&raw));
                if let Some(c) = self.cache {
                    if let Ok(mut guard) = c.files.lock() {
                        guard.insert(path.clone(), Arc::clone(&stripped));
                    }
                }
                Some(stripped)
            })
            .as_deref()
            .map(String::as_str)
    }
}

// ---------------------------------------------------------------------------
// The inference

/// What declares the slot of a field
#[derive(Clone, Debug, PartialEq)]
enum Owner {
    /// An alias of the project, by module and name
    Alias(Name, Name),
    /// A record in a variant of a custom type of the project
    Union(Name, Name),
    /// A record type written in an annotation
    Annotation,
    /// No declaration: an access, a record expression or a pattern
    Use,
}

struct Occurrence {
    module: usize,
    /// Real byte offset in the file (invariant across per-declaration parses)
    byte_start: usize,
    /// Real range in the file
    range: Range,
    owner: Owner,
    slot: u32,
    /// The declaration that the use stands in, for the uncertainty it carries
    declaration: Option<usize>,
    /// True when renaming to `rename_to` conflicts with an existing field in the same record
    rename_has_field: bool,
    /// True when renaming a record-pattern field to `rename_to` would collide with a bound name
    rename_name_taken: bool,
    /// The uses of the variable that a record pattern binds
    bound: Vec<Range>,
}

struct Template {
    params: Vec<u32>,
    body: Ty,
    /// The fields of a record alias in the order of its constructor
    constructor: Option<Vec<Name>>,
    tainted: bool,
}

struct UnionTemplate {
    module: Name,
    name: Name,
    params: Vec<u32>,
    variants: HashMap<Name, Vec<Ty>>,
    tainted: bool,
}

#[derive(Clone)]
enum ValueState {
    InProgress(Ty),
    Done(Rc<Scheme>),
}

#[derive(Clone)]
struct Local {
    scheme: Rc<Scheme>,
    /// The occurrence of a record pattern that binds this variable
    binder: Option<usize>,
}

/// How a type variable that an annotation names for the first time is made
#[derive(Clone, Copy, PartialEq)]
enum NewVars {
    /// One that a scheme or template quantifies
    Generic,
    /// A rigid one at the current level, which a let binding generalizes
    Rigid,
}

struct TypeVars {
    map: HashMap<Name, Ty>,
    new_vars: NewVars,
    tainted: bool,
}

impl TypeVars {
    fn new(new_vars: NewVars) -> Self {
        TypeVars {
            map: HashMap::default(),
            new_vars,
            tainted: false,
        }
    }
}

const GENERIC: u32 = u32::MAX;

/// An expression or a pattern in a module, where the inference is or was
#[derive(Clone, Copy)]
struct Place {
    module: usize,
    range: Range,
    byte_start: usize,
    byte_end: usize,
}

/// Deduplicated `(reach_module, slot)` seeds for one closed record shape.
#[derive(Default)]
struct ClosedShapeSeeds {
    seeds: Vec<(usize, u32)>,
    seen: HashSet<(usize, u32)>,
    multiple_slots: bool,
}

impl ClosedShapeSeeds {
    fn insert(&mut self, seed: (usize, u32)) -> bool {
        if !self.seen.insert(seed) {
            return false;
        }
        if let Some(&(_, first)) = self.seeds.first() {
            if seed.1 != first {
                self.multiple_slots = true;
            }
        }
        self.seeds.push(seed);
        true
    }
}

/// Mutable worklist state for demand-driven scoped inference.
#[derive(Default)]
struct ScopeState {
    /// `(def_m, name) -> exported`: true when visible to importers of `def_m`,
    /// false when private to `def_m` alone.
    watched: HashMap<(usize, Name), bool>,
    /// Newly watched `(def_m, name, exported)` entries queued for propagation.
    pending_watched: Vec<(usize, Name, bool)>,
    /// Watched names visible inside their defining module `def_m`.
    watched_local_by_module: HashMap<usize, Vec<Name>>,
    /// Watched names exported by `def_m` (visible to its direct importers).
    watched_exported_by_module: HashMap<usize, Vec<Name>>,
    /// Closed record shapes (sorted field names) -> `(reach_module, slot)` seeds
    /// carrying that shape, deduplicated by `(reach_module, slot)`.
    /// For project-declared slots `reach_module` is the single declaring module
    /// (so wrapper aliases do not inflate counts, while two distinct records in
    /// one module keep two entries); for package-declared slots `reach_module` is
    /// each project module that references the package record.
    closed_shapes: HashMap<Vec<Name>, ClosedShapeSeeds>,
    /// `slot` -> closed record shapes containing `self.field` at that slot.
    slot_shapes: HashMap<u32, Vec<Vec<Name>>>,
}

/// Which modules the importers of the modules that seed one closed record
/// shape reach, counted once per distinct record slot. Each slot tracks its
/// own `seen` set so multi-seed package slots count each reached module at
/// most once across all wrapping modules, and any module already reached by
/// two distinct slots is not expanded again (those two slots already expanded
/// it and its entire importer cone, bounding total work across all slots to
/// linear in the import graph).
#[derive(Default)]
struct ShapeReach {
    /// The seed entries counted so far, a prefix of the list
    counted: usize,
    /// Modules already reached by each distinct record slot
    slot_seen: HashMap<u32, HashSet<usize>>,
    /// How many distinct same-shape record slots each module is reached from, itself included
    reached_from: HashMap<usize, usize>,
    /// The modules reached from two of them or more
    by_two: Vec<usize>,
}

impl ShapeReach {
    fn count(&mut self, declaring: &[(usize, u32)], importers: &[Vec<usize>]) {
        for &(seed_m, slot) in &declaring[self.counted..] {
            if self.reached_from.get(&seed_m).copied().unwrap_or(0) >= 2 {
                continue;
            }
            let seen = self.slot_seen.entry(slot).or_default();
            if !seen.insert(seed_m) {
                continue;
            }
            let mut queue = VecDeque::from([seed_m]);
            while let Some(c) = queue.pop_front() {
                let from = self.reached_from.entry(c).or_insert(0);
                *from += 1;
                if *from == 2 {
                    self.by_two.push(c);
                }
                if *from > 2 {
                    continue;
                }
                count_work!("module step", importers[c].len());
                for &imp in &importers[c] {
                    if seen.insert(imp) {
                        queue.push_back(imp);
                    }
                }
            }
        }
        self.counted = declaring.len();
    }
}

impl ScopeState {
    /// Watch a symbol once, upgrading private -> exported if discovered as
    /// exported later (e.g., an exposed type/variant/operator sharing a name).
    fn watch(&mut self, def_m: usize, name: Name, exported: bool) -> bool {
        let key = (def_m, name.clone());
        match self.watched.get_mut(&key) {
            None => {
                self.watched.insert(key, exported);
                self.watched_local_by_module
                    .entry(def_m)
                    .or_default()
                    .push(name.clone());
                if exported {
                    self.watched_exported_by_module
                        .entry(def_m)
                        .or_default()
                        .push(name.clone());
                }
                self.pending_watched.push((def_m, name, exported));
                true
            }
            Some(prev_exported) if exported && !*prev_exported => {
                *prev_exported = true;
                self.watched_exported_by_module
                    .entry(def_m)
                    .or_default()
                    .push(name.clone());
                self.pending_watched.push((def_m, name, true));
                true
            }
            Some(_) => false,
        }
    }
}

/// What a top level declaration that another one asks for puts aside
struct TopLevel {
    level: u32,
    scopes: Vec<HashMap<Name, Local>>,
    type_scopes: Vec<HashMap<Name, Ty>>,
    current: Option<Place>,
}

struct Inference<'t> {
    modules: Vec<Module<'t>>,
    /// The modules of each name. Packages can each have an internal module of the same name.
    by_name: HashMap<Name, Vec<usize>>,
    field: Name,
    /// Target new field name during `rename_field`, used to check record/pattern conflicts on the fly
    rename_to: Option<Name>,
    vars: Vec<VarCell>,
    /// Lowest variable index mutated by `bind` during the current top-level check,
    /// used to reclaim temporary local inference variables once a function body finishes.
    min_bound_var: u32,
    slots: Vec<u32>,
    /// Module index that declared each slot (immutable once created).
    slot_module: Vec<usize>,
    /// True when a slot was declared directly inside a project `type alias` or
    /// custom `type` (immutable once created; never merged by `join`, so an
    /// anonymous-record helper unified with a named record stays watched).
    slot_is_declared_named: Vec<bool>,
    /// Ground `Rc` types already known not to require caller watching, retaining
    /// the `Ty` handle so the address cannot be reused while cached.
    not_watchable: HashMap<usize, Ty>,
    /// `scheme_needs_watch` of a type by its address, with the type and the
    /// `type_changes` it was told at
    watch_answers: HashMap<usize, (Ty, u64, bool)>,
    /// The expansion of each alias for its arguments, see `type_named`
    expansions: Expansions,
    /// How many times a variable was bound, two slots were joined or a slot
    /// was named, which can change whether a type needs watching
    type_changes: u64,
    /// Whether each module spells `self.field`, once asked.
    module_has_field: Vec<Option<bool>>,
    level: u32,
    aliases: HashMap<(usize, Name), Option<Rc<Template>>>,
    unions: HashMap<(usize, Name), Option<Rc<UnionTemplate>>>,
    /// Project and package alias, union, and value templates loaded since the last `flush_loaded`,
    /// ensuring lazily expanded declarations register shapes and watches.
    newly_loaded_aliases: Vec<(usize, Name, Rc<Template>)>,
    newly_loaded_unions: Vec<(usize, Name, Rc<UnionTemplate>)>,
    newly_loaded_values: Vec<(usize, Name, Rc<Scheme>)>,
    values: HashMap<(usize, Name), ValueState>,
    checked: HashSet<(usize, Name)>,
    scopes: Vec<HashMap<Name, Local>>,
    /// Type variables of the annotations around, which annotations of let bindings share
    type_scopes: Vec<HashMap<Name, Ty>>,
    /// For each declaration, the first expression or pattern that the inference could not type
    tainted: Vec<Option<Place>>,
    declaration_stack: Vec<usize>,
    /// The expression or pattern that the inference is at
    current: Option<Place>,
    occurrences: Vec<Occurrence>,
    /// Slots of the field in records that packages declare, with the record's name
    package_slots: Vec<(u32, String)>,
    /// Each join of two slots of the field asked about, with where the inference was,
    /// to tell how two records came to share it
    joins: Vec<(u32, u32, Option<Place>)>,
    /// Each call of the constructor of a record alias in the project, by the
    /// alias's module and name. Its arguments follow the fields in order.
    constructor_calls: Vec<((usize, Name), usize, Range)>,
    /// Cached primitive `Ty` instances so literals avoid repeated `Rc` allocations.
    ty_string: Ty,
    ty_bool: Ty,
    ty_char: Ty,
    ty_float: Ty,
    name_list: Name,
    /// Project declarations (or fallback error spans) that failed to parse cleanly
    /// with tree-sitter; checked in `check_sure` against `self.field` and, during
    /// field removal, any watched record-alias constructor name.
    failed_decls: Vec<(usize, DeclSpan)>,
    /// `(module, alias_name)` pairs whose record constructor uses are being
    /// collected during `RunMode::Removal`, so broken declarations spelling
    /// `alias_name` trigger a refusal even when they do not spell `self.field`.
    constructor_watch: Vec<(usize, Name)>,
    /// Bounded chunk of full-file trees pre-parsed in parallel (or retrieved
    /// from the workspace byte-budgeted `TreeCache`) while checking a batch of
    /// modules; always cleared at the end of each chunk (~32 trees max).
    active_trees: HashMap<usize, Arc<Tree>>,
    /// What `parse_decl_span` gave for the values of long modules that are
    /// about to be checked, by module and first byte
    ready_values: HashMap<(usize, usize), Option<(DeclTree, bool)>>,
    /// Optional shared workspace `TreeCache` reused across warm calls.
    tree_cache: Option<&'t Mutex<TreeCache>>,
}

/// Number of modules parsed in parallel per bounded chunk during scoped inference.
const PARSE_CHUNK_SIZE: usize = 32;

impl<'t> Inference<'t> {
    fn new(store: &'t LazyStore<'t>, field: &str, rename_to: Option<&str>) -> Self {
        let mut modules = Vec::with_capacity(store.package_entries.len() + store.project.len());
        for (idx, (package, name, _)) in store.package_entries.iter().enumerate() {
            modules.push(Module::package(idx, *package, name.clone(), store));
        }
        for module in store.project {
            if let Some(m) = Module::project(module.uri, module.source, module.source_arc, store) {
                modules.push(m);
            }
        }
        let mut by_name: HashMap<Name, Vec<usize>> = HashMap::default();
        for (index, module) in modules.iter().enumerate() {
            by_name.entry(module.name.clone()).or_default().push(index);
        }
        let module_count = modules.len();
        Inference {
            modules,
            by_name,
            field: field.into(),
            rename_to: rename_to.map(Name::from),
            vars: Vec::new(),
            min_bound_var: u32::MAX,
            slots: Vec::new(),
            slot_module: Vec::new(),
            slot_is_declared_named: Vec::new(),
            not_watchable: HashMap::default(),
            watch_answers: HashMap::default(),
            expansions: HashMap::default(),
            type_changes: 0,
            module_has_field: vec![None; module_count],
            level: 0,
            aliases: HashMap::default(),
            unions: HashMap::default(),
            newly_loaded_aliases: Vec::new(),
            newly_loaded_unions: Vec::new(),
            newly_loaded_values: Vec::new(),
            values: HashMap::default(),
            checked: HashSet::default(),
            scopes: Vec::new(),
            type_scopes: Vec::new(),
            tainted: Vec::new(),
            declaration_stack: Vec::new(),
            current: None,
            occurrences: Vec::new(),
            package_slots: Vec::new(),
            joins: Vec::new(),
            constructor_calls: Vec::new(),
            ty_string: con("String", "String", Vec::new()),
            ty_bool: con("Basics", "Bool", Vec::new()),
            ty_char: con("Char", "Char", Vec::new()),
            ty_float: con("Basics", "Float", Vec::new()),
            name_list: Name::from("List"),
            failed_decls: Vec::new(),
            constructor_watch: Vec::new(),
            active_trees: HashMap::default(),
            ready_values: HashMap::default(),
            tree_cache: store.tree_cache,
        }
    }

    fn preparse_chunk(&mut self, mods: &[usize]) {
        self.active_trees.clear();
        self.ready_values.clear();
        if mods.is_empty() {
            return;
        }
        let mut misses: Vec<(usize, &str)> = Vec::new();
        if let Some(tc) = self.tree_cache {
            if let Ok(mut guard) = tc.lock() {
                for &m in mods {
                    if let (Some(uri), Some(arc)) =
                        (self.modules[m].uri, self.modules[m].source_arc())
                    {
                        if let Some(tree) = guard.get(uri, arc) {
                            self.active_trees.insert(m, tree);
                            continue;
                        }
                    }
                    misses.push((m, self.modules[m].source()));
                }
            } else {
                for &m in mods {
                    misses.push((m, self.modules[m].source()));
                }
            }
        } else {
            if mods.len() < 2 {
                return;
            }
            for &m in mods {
                misses.push((m, self.modules[m].source()));
            }
        }
        // Of a long module only the values that will be checked are parsed
        let is_long = |(_, source): &(usize, &str)| source.len() > LONG_SOURCE;
        let (long, misses): (Vec<_>, Vec<_>) = misses.into_iter().partition(is_long);
        for (m, source) in long {
            let mut entries = self.modules[m].declarations_spelling(&self.field);
            entries.retain(|entry| entry.kind == DeclKind::Value);
            let parsed = crate::parallel::in_parallel(&entries, |entry| {
                let tree = parse_decl_span(source, entry.span, &["value_declaration"]);
                ((m, entry.span.start_byte), tree)
            });
            self.ready_values.extend(parsed);
        }
        if misses.is_empty() {
            return;
        }
        let parsed: Vec<(usize, Option<Tree>)> = if misses.len() >= 2 {
            crate::parallel::in_parallel(&misses, |(m, src)| (*m, ElmParser::new().parse(src)))
        } else {
            misses
                .into_iter()
                .map(|(m, src)| (m, ElmParser::new().parse(src)))
                .collect()
        };
        let mut to_cache: Vec<(String, Arc<str>, Arc<Tree>)> = Vec::new();
        for (m, tree) in parsed {
            if let Some(tree) = tree {
                let tree = Arc::new(tree);
                if self.tree_cache.is_some() {
                    if let (Some(uri), Some(arc)) =
                        (self.modules[m].uri, self.modules[m].source_arc())
                    {
                        to_cache.push((uri.to_string(), Arc::clone(arc), Arc::clone(&tree)));
                    }
                }
                self.active_trees.insert(m, tree);
            }
        }
        if !to_cache.is_empty() {
            if let Some(tc) = self.tree_cache {
                if let Ok(mut guard) = tc.lock() {
                    for (uri, arc, tree) in to_cache {
                        guard.insert(uri, arc, tree);
                    }
                }
            }
        }
    }

    fn record_failed_decl(&mut self, m: usize, span: DeclSpan) {
        if !self.is_project(m) {
            return;
        }
        if self
            .failed_decls
            .iter()
            .any(|&(mod_idx, s)| mod_idx == m && s.start_byte == span.start_byte)
        {
            return;
        }
        self.failed_decls.push((m, span));
    }

    fn decl_tree_for(
        &mut self,
        m: usize,
        span: DeclSpan,
        expected_kinds: &[&str],
    ) -> Option<DeclTree> {
        let full = self.modules[m].source();
        if let Some(tree) = self.active_trees.get(&m) {
            if find_top_level_decl(tree.root_node(), span.start_byte).is_some_and(|n| {
                !n.has_error()
                    && expected_kinds.contains(&n.kind())
                    && n.end_byte() >= span.end_byte
            }) {
                return Some(DeclTree::Shared(Arc::clone(tree)));
            }
        } else if let (Some(tc), Some(uri), Some(arc)) = (
            self.tree_cache,
            self.modules[m].uri,
            self.modules[m].source_arc(),
        ) {
            let cached = tc.lock().ok().and_then(|mut guard| guard.get(uri, arc));
            if let Some(tree) = cached {
                let clean = find_top_level_decl(tree.root_node(), span.start_byte).is_some_and(
                    |n| {
                        !n.has_error()
                            && expected_kinds.contains(&n.kind())
                            && n.end_byte() >= span.end_byte
                    },
                );
                if clean {
                    return Some(DeclTree::Shared(tree));
                }
            }
        }
        let parsed = match self.ready_values.remove(&(m, span.start_byte)) {
            Some(parsed) => parsed,
            None => parse_decl_span(full, span, expected_kinds),
        };
        let is_clean = parsed.as_ref().is_some_and(|(_, clean)| *clean);
        if !is_clean {
            self.record_failed_decl(m, span);
        }
        parsed.map(|(tree, _)| tree)
    }

    fn has_field(&mut self, m: usize) -> bool {
        if let Some(cached) = self.module_has_field[m] {
            return cached;
        }
        let found = self.modules[m].spells(&self.field);
        self.module_has_field[m] = Some(found);
        found
    }

    /// Check the single top-level declaration in `m` that spans `byte_offset`.
    fn check_enclosing_declaration(&mut self, m: usize, byte_offset: usize) {
        let found = self.modules[m]
            .body()
            .entries
            .iter()
            .find(|entry| {
                entry.span.start_byte <= byte_offset && byte_offset <= entry.span.end_byte
            })
            .cloned();
        let Some(entry) = found else {
            return;
        };
        match entry.kind {
            DeclKind::TypeAlias => {
                self.alias_template(m, &entry.name);
            }
            DeclKind::Type => {
                self.union_template(m, &entry.name);
            }
            DeclKind::TypeAnnotation | DeclKind::PortAnnotation => {
                self.value_scheme(m, &entry.name);
                self.check_value(m, &entry.name);
            }
            DeclKind::Value => {
                self.check_value(m, &entry.name);
            }
        }
    }

    /// Infer only the modules and declarations reachable from the target field/type,
    /// expanding via a fixed-point worklist whenever extensible/anonymous records or
    /// structural unification bridge into additional modules.
    fn run_scoped(&mut self, uri: &str, node_byte: usize, mode: RunMode) {
        let Some(start_m) = self.modules.iter().position(|m| m.uri == Some(uri)) else {
            return;
        };

        // Step 0: Check only the declaration surrounding the cursor.
        self.check_enclosing_declaration(start_m, node_byte);
        if mode == RunMode::Definition && self.declaration_of(uri, node_byte).is_ok() {
            return;
        }

        // Build lightweight project import adjacency lists from the already-scanned headers.
        let n = self.modules.len();
        let mut direct_imports: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut direct_importers: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (m, imports) in direct_imports.iter_mut().enumerate() {
            if !self.is_project(m) {
                continue;
            }
            let import_names: Vec<Name> = self.modules[m]
                .imports()
                .iter()
                .map(|i| i.module.clone())
                .collect();
            for imp_name in import_names {
                if let Some(dep) = self.module_named(m, &imp_name) {
                    if self.is_project(dep) && dep != m && !imports.contains(&dep) {
                        imports.push(dep);
                        direct_importers[dep].push(m);
                    }
                }
            }
        }

        // Seed modules: the cursor's module plus any declaring module already joined with its slot.
        let target_occ = self
            .occurrences
            .iter()
            .position(|o| o.module == start_m && o.byte_start == node_byte);
        let mut active_modules: HashSet<usize> = HashSet::default();
        let mut pending_active: Vec<usize> = Vec::new();
        let add_cone = |seed: usize,
                        active: &mut HashSet<usize>,
                        pending: &mut Vec<usize>,
                        importers: &[Vec<usize>]| {
            let mut queue = VecDeque::new();
            if active.insert(seed) {
                pending.push(seed);
                queue.push_back(seed);
            }
            while let Some(cur) = queue.pop_front() {
                for &imp in &importers[cur] {
                    if active.insert(imp) {
                        pending.push(imp);
                        queue.push_back(imp);
                    }
                }
            }
        };

        let mut seeds = vec![start_m];
        if let Some(occ_idx) = target_occ {
            let target_root = self.find(self.occurrences[occ_idx].slot);
            for i in 0..self.occurrences.len() {
                if self.find(self.occurrences[i].slot) == target_root {
                    let om = self.occurrences[i].module;
                    if !seeds.contains(&om) {
                        seeds.push(om);
                    }
                }
            }
        }
        for seed in seeds {
            add_cone(seed, &mut active_modules, &mut pending_active, &direct_importers);
        }

        let mut scanned_deps: HashSet<usize> = HashSet::default();
        let mut scanned_pkg_deps: HashSet<usize> = HashSet::default();
        let mut pkg_imports_followed: HashSet<usize> = HashSet::default();
        let mut pkg_imports_of: HashMap<usize, Vec<usize>> = HashMap::default();
        let mut pkg_importers: HashMap<usize, Vec<usize>> = HashMap::default();
        let mut state = ScopeState::default();
        let mut checked_same_shape: HashSet<usize> = HashSet::default();
        let mut checked_constructors: HashSet<(usize, Name, usize)> = HashSet::default();
        // The active modules whose imports step 2 has followed, and the modules
        // it reached through them
        let mut deps_followed: HashSet<usize> = HashSet::default();
        let mut deps_reached: HashSet<usize> = HashSet::default();
        // For each closed record shape, which modules the importers of the
        // modules that declare it reach, as step 5 counts them
        let mut shape_reach: HashMap<Vec<Name>, ShapeReach> = HashMap::default();

        // Flush any aliases, custom types, or values already loaded in Step 0.
        self.flush_loaded(&mut state);

        loop {
            let mut progress = false;
            let mut new_pkg_seeds: Vec<usize> = Vec::new();

            // 1. Check declarations mentioning `self.field` (or already-watched symbols) in newly activated modules.
            if !pending_active.is_empty() {
                progress = true;
                let mut batch = std::mem::take(&mut pending_active);
                batch.sort_by(|a, b| self.modules[*a].name.cmp(&self.modules[*b].name));
                for &m in &batch {
                    if pkg_imports_followed.insert(m) {
                        new_pkg_seeds.push(m);
                    }
                }
                for chunk in batch.chunks(PARSE_CHUNK_SIZE) {
                    let mut to_preparse: Vec<usize> = Vec::new();
                    for &m in chunk {
                        if self.has_field(m) {
                            let src_len = self.modules[m].source().len();
                            let decls = self.modules[m].declarations_spelling(&self.field);
                            if decls.len() >= 2
                                || decls
                                    .iter()
                                    .map(|d| d.span.end_byte.saturating_sub(d.span.start_byte))
                                    .sum::<usize>()
                                    * 2
                                    >= src_len
                            {
                                to_preparse.push(m);
                            }
                        }
                    }
                    self.preparse_chunk(&to_preparse);
                    for &m in chunk {
                        if self.has_field(m) {
                            let field = self.field.clone();
                            self.check_module_decls_matching(m, &field, false, &mut state);
                        }
                        let existing_names: Vec<Name> = state
                            .watched_local_by_module
                            .get(&m)
                            .into_iter()
                            .flatten()
                            .chain(
                                direct_imports[m]
                                    .iter()
                                    .chain(pkg_imports_of.get(&m).into_iter().flatten())
                                    .flat_map(|def_m| {
                                        state
                                            .watched_exported_by_module
                                            .get(def_m)
                                            .into_iter()
                                            .flatten()
                                    }),
                            )
                            .cloned()
                            .collect();
                        for name in existing_names {
                            if self.modules[m].spells(&name) {
                                self.check_module_decls_matching(m, &name, false, &mut state);
                            }
                        }
                    }
                    self.active_trees.clear();
                    self.ready_values.clear();
                }
            }

            // 2. Scan field-mentioning declarations in transitive project dependencies of active_modules
            // (catches extensible-record helpers, private helpers feeding exported functions,
            // private/public aliases, and open-record custom types outside the target's import cone).
            // The imports are followed from the modules that became active since the last round, and
            // from what they reach: the modules reached before stay reached.
            let mut dep_queue: VecDeque<usize> = active_modules
                .iter()
                .copied()
                .filter(|m| deps_followed.insert(*m))
                .collect();
            let mut new_deps: Vec<usize> = Vec::new();
            while let Some(cur) = dep_queue.pop_front() {
                count_work!("module step", direct_imports[cur].len());
                for &dep in &direct_imports[cur] {
                    if !active_modules.contains(&dep) && deps_reached.insert(dep) {
                        dep_queue.push_back(dep);
                        if scanned_deps.insert(dep) {
                            new_deps.push(dep);
                        }
                    }
                }
            }
            if !new_deps.is_empty() {
                new_deps.sort_by(|a, b| self.modules[*a].name.cmp(&self.modules[*b].name));
                for &d in &new_deps {
                    if pkg_imports_followed.insert(d) {
                        new_pkg_seeds.push(d);
                    }
                }
                for d in new_deps {
                    if self.has_field(d) {
                        progress = true;
                        let field = self.field.clone();
                        self.check_module_decls_matching(d, &field, true, &mut state);
                    }
                    let existing_names: Vec<Name> = direct_imports[d]
                        .iter()
                        .chain(pkg_imports_of.get(&d).into_iter().flatten())
                        .flat_map(|def_m| {
                            state
                                .watched_exported_by_module
                                .get(def_m)
                                .into_iter()
                                .flatten()
                        })
                        .cloned()
                        .collect();
                    for name in existing_names {
                        if self.modules[d].spells(&name) {
                            progress = true;
                            self.check_module_decls_matching(d, &name, true, &mut state);
                        }
                    }
                }
            }

            // 2b. Lazily follow package imports of newly reached project/package modules
            // so package records like `Browser.Internal.Page` -> `Browser.Document` are
            // discovered even when project callers never spell `self.field` directly.
            if !new_pkg_seeds.is_empty() {
                let mut pkg_queue: VecDeque<usize> = new_pkg_seeds.into_iter().collect();
                let mut new_pkg_deps: Vec<usize> = Vec::new();
                let mut seed_project_mods: Vec<usize> = Vec::new();
                while let Some(cur) = pkg_queue.pop_front() {
                    let is_proj = self.is_project(cur);
                    let import_names: Vec<Name> = self.modules[cur]
                        .imports()
                        .iter()
                        .map(|i| i.module.clone())
                        .collect();
                    let mut direct_pkgs: Vec<usize> = Vec::new();
                    for imp_name in import_names {
                        if let Some(dep) = self.module_named(cur, &imp_name) {
                            if !self.is_project(dep) && dep != cur && !direct_pkgs.contains(&dep) {
                                direct_pkgs.push(dep);
                                pkg_importers.entry(dep).or_default().push(cur);
                                if scanned_pkg_deps.insert(dep) {
                                    new_pkg_deps.push(dep);
                                    if pkg_imports_followed.insert(dep) {
                                        pkg_queue.push_back(dep);
                                    }
                                }
                            }
                        }
                    }
                    if !direct_pkgs.is_empty() {
                        pkg_imports_of.insert(cur, direct_pkgs);
                        if is_proj {
                            seed_project_mods.push(cur);
                        }
                    }
                }
                if !new_pkg_deps.is_empty() {
                    new_pkg_deps.sort_by(|a, b| self.modules[*a].name.cmp(&self.modules[*b].name));
                    for pkg_m in new_pkg_deps {
                        if self.has_field(pkg_m) {
                            progress = true;
                            let field = self.field.clone();
                            self.check_module_decls_matching(pkg_m, &field, true, &mut state);
                        }
                        let existing_names: Vec<Name> = pkg_imports_of
                            .get(&pkg_m)
                            .into_iter()
                            .flatten()
                            .flat_map(|def_m| {
                                state
                                    .watched_exported_by_module
                                    .get(def_m)
                                    .into_iter()
                                    .flatten()
                            })
                            .cloned()
                            .collect();
                        for name in existing_names {
                            if self.modules[pkg_m].spells(&name) {
                                progress = true;
                                self.check_module_decls_matching(pkg_m, &name, true, &mut state);
                            }
                        }
                    }
                }
                // Project seeds that already ran Step 1/2 before `pkg_imports_of` was populated
                // check any previously watched package exports now.
                for m in seed_project_mods {
                    let existing_pkg_names: Vec<Name> = pkg_imports_of
                        .get(&m)
                        .into_iter()
                        .flatten()
                        .flat_map(|def_m| {
                            state
                                .watched_exported_by_module
                                .get(def_m)
                                .into_iter()
                                .flatten()
                        })
                        .cloned()
                        .collect();
                    let dep_scan = !active_modules.contains(&m);
                    for name in existing_pkg_names {
                        if self.modules[m].spells(&name) {
                            progress = true;
                            self.check_module_decls_matching(m, &name, dep_scan, &mut state);
                        }
                    }
                }
            }

            if self.flush_loaded(&mut state) {
                progress = true;
            }

            // 3. Propagate newly discovered watched types, variants, values, and operators.
            // Private watched symbols propagate only within their defining module; exported
            // ones propagate to the defining module and its direct importers.
            let pending_watched = std::mem::take(&mut state.pending_watched);
            if !pending_watched.is_empty() {
                progress = true;
                let exported_for_words: Vec<(usize, Name)> = pending_watched
                    .iter()
                    .filter(|(def_m, _, exported)| *exported && self.is_project(*def_m))
                    .map(|(def_m, name, _)| (*def_m, name.clone()))
                    .collect();
                // Where a module declares many exported watched names, as a module of helpers does,
                // each importer is read once for all of them.
                let mut spellers = self.spellers_of_many(&exported_for_words, &direct_importers);
                for (def_m, sym_name, exported) in pending_watched {
                    let candidates: Vec<usize> = if !exported {
                        if self.modules[def_m].spells(&sym_name) {
                            vec![def_m]
                        } else {
                            Vec::new()
                        }
                    } else if self.is_project(def_m) {
                        match spellers.remove(&(def_m, sym_name.clone())) {
                            Some(spelling) => spelling,
                            None => std::iter::once(def_m)
                                .chain(direct_importers[def_m].iter().copied())
                                .filter(|m| self.modules[*m].spells(&sym_name))
                                .collect(),
                        }
                    } else {
                        std::iter::once(def_m)
                            .chain(pkg_importers.get(&def_m).into_iter().flatten().copied())
                            .filter(|m| self.modules[*m].spells(&sym_name))
                            .collect()
                    };
                    for m in candidates {
                        let dep_scan = if active_modules.contains(&m) {
                            false
                        } else if scanned_deps.contains(&m) || scanned_pkg_deps.contains(&m) {
                            true
                        } else {
                            continue;
                        };
                        self.check_module_decls_matching(m, &sym_name, dep_scan, &mut state);
                    }
                }
            }

            // 4. For field removal, collect constructor calls of any record alias in the target's class.
            if mode == RunMode::Removal {
                let target_root = target_occ.map(|idx| self.find(self.occurrences[idx].slot));
                let target_aliases: Vec<(usize, Name)> = if let Some(root) = target_root {
                    let mut list = Vec::new();
                    for i in 0..self.occurrences.len() {
                        if self.find(self.occurrences[i].slot) == root {
                            if let Owner::Alias(_, alias_name) = &self.occurrences[i].owner {
                                let pair = (self.occurrences[i].module, alias_name.clone());
                                if self.modules[pair.0].is_record_alias(&pair.1)
                                    && !list.contains(&pair)
                                {
                                    list.push(pair);
                                }
                            }
                        }
                    }
                    list
                } else {
                    Vec::new()
                };
                for (alias_m, alias_name) in target_aliases {
                    let mut candidates = vec![alias_m];
                    candidates.extend(direct_importers[alias_m].iter().copied());
                    for m in candidates {
                        if !checked_constructors.insert((alias_m, alias_name.clone(), m)) {
                            continue;
                        }
                        if !self.modules[m].spells(&alias_name) {
                            continue;
                        }
                        progress = true;
                        self.check_value_bodies_matching(m, &alias_name);
                    }
                }
            }

            if self.flush_loaded(&mut state) {
                progress = true;
            }

            // 5. Same-shape closed records: only for closed record shapes belonging to the
            // target slot's equivalence class, if two or more distinct closed record slots
            // declare the exact same field set, check active modules that can transitively
            // reach two of them.
            let target_shapes: HashSet<Vec<Name>> = if let Some(occ_idx) = target_occ {
                let target_root = self.find(self.occurrences[occ_idx].slot);
                let mut shapes = HashSet::default();
                for i in 0..self.occurrences.len() {
                    let slot = self.occurrences[i].slot;
                    if self.find(slot) == target_root {
                        if let Some(list) = state.slot_shapes.get(&slot) {
                            shapes.extend(list.iter().cloned());
                        }
                    }
                }
                shapes
            } else {
                HashSet::default()
            };
            let mut candidate_same_shape: HashSet<usize> = HashSet::default();
            for shape in &target_shapes {
                if let Some(declaring) = state.closed_shapes.get(shape) {
                    if declaring.multiple_slots {
                        let reach = shape_reach.entry(shape.clone()).or_default();
                        reach.count(&declaring.seeds, &direct_importers);
                        candidate_same_shape.extend(
                            reach
                                .by_two
                                .iter()
                                .copied()
                                .filter(|c| active_modules.contains(c)),
                        );
                    }
                }
            }
            let mut to_check: Vec<usize> = candidate_same_shape
                .into_iter()
                .filter(|m| checked_same_shape.insert(*m))
                .collect();
            if !to_check.is_empty() {
                progress = true;
                to_check.sort_by(|a, b| self.modules[*a].name.cmp(&self.modules[*b].name));
                for m in to_check {
                    self.check_all_module_values(m);
                }
            }

            if self.flush_loaded(&mut state) {
                progress = true;
            }

            // 6. Slot-bridge expansion: if any slot in a module outside `active_modules` joined
            // with our target's slot, pull that module and its importers into `active_modules`.
            if let Some(occ_idx) = target_occ {
                let target_root = self.find(self.occurrences[occ_idx].slot);
                let mut new_bridges = Vec::new();
                for i in 0..self.occurrences.len() {
                    if self.find(self.occurrences[i].slot) == target_root {
                        let om = self.occurrences[i].module;
                        if self.is_project(om) && !active_modules.contains(&om) {
                            new_bridges.push(om);
                        }
                    }
                }
                for bridge in new_bridges {
                    progress = true;
                    add_cone(
                        bridge,
                        &mut active_modules,
                        &mut pending_active,
                        &direct_importers,
                    );
                }
            }

            if mode == RunMode::Definition && self.declaration_of(uri, node_byte).is_ok() {
                return;
            }
            if !progress {
                break;
            }
        }
    }

    /// For the watched names of each module that has `MANY_WATCHED` of them
    /// or more among `pending`, the modules among it and its importers that
    /// spell each one, in that order. Each of those modules is read once, by
    /// its words, instead of once for each name.
    fn spellers_of_many(
        &self,
        pending: &[(usize, Name)],
        importers: &[Vec<usize>],
    ) -> HashMap<(usize, Name), Vec<usize>> {
        let mut by_module: HashMap<usize, HashSet<&str>> = HashMap::default();
        for (def_m, name) in pending {
            if is_word(name) {
                by_module.entry(*def_m).or_default().insert(name);
            }
        }
        let mut spellers: HashMap<(usize, Name), Vec<usize>> = HashMap::default();
        for (def_m, names) in by_module {
            if names.len() < MANY_WATCHED {
                continue;
            }
            for name in &names {
                spellers.insert((def_m, Name::from(*name)), Vec::new());
            }
            for m in std::iter::once(def_m).chain(importers[def_m].iter().copied()) {
                count_work!("word lookup", self.modules[m].words_now().all.len());
                for word in self.modules[m].words_now().all() {
                    if let Some(name) = names.get(word) {
                        if let Some(list) = spellers.get_mut(&(def_m, Name::from(*name))) {
                            list.push(m);
                        }
                    }
                }
            }
        }
        spellers
    }

    /// Check top-level declarations in `m` whose source text spells `needle`.
    /// When `dep_scan` is true (dependency scanning), loads types and value schemes
    /// (including private helpers/aliases that feed exported functions) without
    /// eagerly checking annotated function bodies until the module bridges in.
    fn check_module_decls_matching(
        &mut self,
        m: usize,
        needle: &str,
        dep_scan: bool,
        state: &mut ScopeState,
    ) {
        if !dep_scan && self.is_project(m) && needle == self.field.as_ref() {
            let err_spans: Vec<DeclSpan> = self.modules[m].body().error_spans.clone();
            for span in err_spans {
                self.record_failed_decl(m, span);
            }
        }
        let decls = self.modules[m].declarations_spelling(needle);
        for entry in decls {
            let name = entry.name.as_str();
            match entry.kind {
                DeclKind::TypeAlias => {
                    self.alias_template(m, name);
                }
                DeclKind::Type => {
                    self.union_template(m, name);
                }
                DeclKind::TypeAnnotation | DeclKind::PortAnnotation => {
                    if let Some(scheme) = self.value_scheme(m, name) {
                        if self.scheme_needs_watch(&scheme.ty) {
                            self.watch_value_and_operators(m, name, state);
                        }
                    }
                    if !dep_scan {
                        self.check_value(m, name);
                    }
                }
                DeclKind::Value => {
                    if !dep_scan {
                        self.check_value(m, name);
                    }
                    if let Some(scheme) = self.value_scheme(m, name) {
                        if self.scheme_needs_watch(&scheme.ty) {
                            self.watch_value_and_operators(m, name, state);
                        }
                    }
                }
            }
        }
    }

    /// Watch a value and any `infix` operator aliasing it (in Elm 0.19, `infix`
    /// declarations live in `elm/*` and `elm-explorations/*` packages).
    fn watch_value_and_operators(&self, m: usize, name: &str, state: &mut ScopeState) -> bool {
        let mut changed = state.watch(m, Name::from(name), self.modules[m].exports_value(name));
        let mut ops: Vec<(Name, bool)> = self.modules[m]
            .body()
            .operators
            .iter()
            .filter(|(_, op)| op.value.as_ref() == name)
            .map(|(op_name, _)| (op_name.clone(), self.modules[m].exports_operator(op_name)))
            .collect();
        ops.sort_by(|a, b| a.0.cmp(&b.0));
        for (op_name, exported) in ops {
            changed |= state.watch(m, op_name, exported);
        }
        changed
    }

    /// Record open-record watches, recursive closed-record shapes, and watched
    /// value schemes for every project alias, custom type, or value loaded since
    /// the last flush. Returns `true` when new watched symbols or shapes were recorded.
    fn flush_loaded(&mut self, state: &mut ScopeState) -> bool {
        let mut changed = false;
        while !self.newly_loaded_aliases.is_empty()
            || !self.newly_loaded_unions.is_empty()
            || !self.newly_loaded_values.is_empty()
        {
            let aliases = std::mem::take(&mut self.newly_loaded_aliases);
            for (m, name, tmpl) in aliases {
                if self.record_alias_metadata(m, &name, &tmpl, state) {
                    changed = true;
                }
            }
            let unions = std::mem::take(&mut self.newly_loaded_unions);
            for (m, name, tmpl) in unions {
                if self.record_union_metadata(m, &name, &tmpl, state) {
                    changed = true;
                }
            }
            let values = std::mem::take(&mut self.newly_loaded_values);
            for (m, name, scheme) in values {
                if self.scheme_needs_watch(&scheme.ty)
                    && self.watch_value_and_operators(m, &name, state)
                {
                    changed = true;
                }
            }
        }
        changed
    }

    /// Check only `value_declaration` bodies (ignoring type annotations) containing `needle`,
    /// used to locate positional record constructor calls for `remove_field`.
    fn check_value_bodies_matching(&mut self, m: usize, needle: &str) {
        if self.is_project(m) {
            let pair = (m, Name::from(needle));
            if !self.constructor_watch.contains(&pair) {
                self.constructor_watch.push(pair);
            }
            let err_spans: Vec<DeclSpan> = self.modules[m].body().error_spans.clone();
            for span in err_spans {
                self.record_failed_decl(m, span);
            }
        }
        let names: Vec<String> = self.modules[m]
            .declarations_spelling(needle)
            .into_iter()
            .filter(|entry| entry.kind == DeclKind::Value)
            .map(|entry| entry.name)
            .collect();
        for name in names {
            self.check_value(m, &name);
        }
    }

    fn check_all_module_values(&mut self, m: usize) {
        let names: Vec<String> = self.modules[m]
            .body()
            .entries
            .iter()
            .filter(|entry| entry.kind == DeclKind::Value)
            .map(|entry| entry.name.clone())
            .collect();
        for name in names {
            self.check_value(m, &name);
        }
    }

    fn record_alias_metadata(
        &mut self,
        m: usize,
        name: &str,
        tmpl: &Template,
        state: &mut ScopeState,
    ) -> bool {
        let mut changed = false;
        if self.scheme_needs_watch(&tmpl.body) {
            let exported = self.modules[m].exports_type(name);
            changed |= state.watch(m, Name::from(name), exported);
        }
        if self.is_project(m) {
            changed |=
                self.record_closed_record_shapes(m, &tmpl.body, state, &mut HashSet::default());
        }
        changed
    }

    fn record_union_metadata(
        &mut self,
        m: usize,
        type_name: &str,
        tmpl: &UnionTemplate,
        state: &mut ScopeState,
    ) -> bool {
        let mut changed = false;
        let is_proj = self.is_project(m);
        let mut variant_names: Vec<&Name> = tmpl.variants.keys().collect();
        variant_names.sort();
        for variant_name in variant_names {
            let args = &tmpl.variants[variant_name];
            let mut needs_watch = false;
            for arg in args {
                if is_proj {
                    changed |=
                        self.record_closed_record_shapes(m, arg, state, &mut HashSet::default());
                }
                if !needs_watch && self.scheme_needs_watch(arg) {
                    needs_watch = true;
                }
            }
            if needs_watch {
                let type_exported = self.modules[m].exports_type(type_name);
                let variant_exported = self.modules[m].exports_variant(variant_name);
                changed |= state.watch(m, Name::from(type_name), type_exported);
                changed |= state.watch(m, variant_name.clone(), variant_exported);
            }
        }
        changed
    }

    fn record_closed_record_shapes(
        &mut self,
        m: usize,
        ty: &Ty,
        state: &mut ScopeState,
        seen: &mut HashSet<usize>,
    ) -> bool {
        match self.prune(ty) {
            Ty::Record(r) => {
                let ptr = Rc::as_ptr(&r) as usize;
                if !seen.insert(ptr) {
                    return false;
                }
                let mut changed = false;
                let (fields, tail) = self.flatten(&r);
                if matches!(tail, Ok(None)) {
                    if let Ok(idx) = fields
                        .binary_search_by(|f| f.name.as_ref().cmp(self.field.as_ref()))
                    {
                        let slot = fields[idx].slot;
                        if slot != NO_SLOT {
                            let decl_m = self.slot_module[slot as usize];
                            let reach_m = if self.is_project(decl_m) { decl_m } else { m };
                            let shape: Vec<Name> =
                                fields.iter().map(|f| f.name.clone()).collect();
                            let entry = state.closed_shapes.entry(shape.clone()).or_default();
                            if entry.insert((reach_m, slot)) {
                                changed = true;
                            }
                            let sentry = state.slot_shapes.entry(slot).or_default();
                            if !sentry.contains(&shape) {
                                sentry.push(shape);
                                changed = true;
                            }
                        }
                    }
                }
                for f in fields.iter() {
                    changed |= self.record_closed_record_shapes(m, &f.ty, state, seen);
                }
                changed
            }
            Ty::Con(c) => {
                let ptr = Rc::as_ptr(&c) as usize;
                if !seen.insert(ptr) {
                    return false;
                }
                let mut changed = false;
                for arg in &c.args {
                    changed |= self.record_closed_record_shapes(m, arg, state, seen);
                }
                changed
            }
            Ty::Fun(f) => {
                let ptr = Rc::as_ptr(&f) as usize;
                if !seen.insert(ptr) {
                    return false;
                }
                let mut changed = self.record_closed_record_shapes(m, &f.param, state, seen);
                changed |= self.record_closed_record_shapes(m, &f.ret, state, seen);
                changed
            }
            Ty::Tuple(t) => {
                let ptr = Rc::as_ptr(&t) as usize;
                if !seen.insert(ptr) {
                    return false;
                }
                let mut changed = false;
                for e in &t.elems {
                    changed |= self.record_closed_record_shapes(m, e, state, seen);
                }
                changed
            }
            Ty::Var(_) | Ty::Unit | Ty::Unknown => false,
        }
    }

    /// True when a type contains an open, anonymous, or package-declared record carrying
    /// `self.field`, so callers or aliases that do not spell `self.field` can still unify its slot.
    fn scheme_needs_watch(&mut self, ty: &Ty) -> bool {
        // The answer stays until a variable is bound or the slots change.
        // The cache holds the type, so that its address is not another's.
        let key = ty.address();
        if let Some((_, changes, watch)) = key.and_then(|key| self.watch_answers.get(&key)) {
            if *changes == self.type_changes {
                return *watch;
            }
        }
        let mut seen = HashSet::default();
        let watch = self.ty_needs_watch(ty, &mut seen);
        if let Some(key) = key {
            self.watch_answers
                .insert(key, (ty.clone(), self.type_changes, watch));
        }
        watch
    }

    fn ty_needs_watch(&mut self, ty: &Ty, seen: &mut HashSet<usize>) -> bool {
        count_work!("watch step", 1);
        match self.prune(ty) {
            Ty::Record(r) => {
                let ptr = Rc::as_ptr(&r) as usize;
                if self.not_watchable.contains_key(&ptr) || !seen.insert(ptr) {
                    return false;
                }
                let watch = {
                    let (fields, tail) = self.flatten(&r);
                    if let Ok(idx) = fields
                        .binary_search_by(|f| f.name.as_ref().cmp(self.field.as_ref()))
                    {
                        let f = &fields[idx];
                        if !matches!(tail, Ok(None)) {
                            return true;
                        }
                        if f.slot != NO_SLOT && !self.slot_is_declared_named[f.slot as usize] {
                            return true;
                        }
                    }
                    fields.iter().any(|f| self.ty_needs_watch(&f.ty, seen))
                };
                if !watch && !r.has_vars {
                    self.not_watchable.insert(ptr, Ty::Record(r));
                }
                watch
            }
            Ty::Con(c) => {
                let ptr = Rc::as_ptr(&c) as usize;
                if self.not_watchable.contains_key(&ptr) || !seen.insert(ptr) {
                    return false;
                }
                let watch = c.args.iter().any(|t| self.ty_needs_watch(t, seen));
                if !watch && !c.has_vars {
                    self.not_watchable.insert(ptr, Ty::Con(c));
                }
                watch
            }
            Ty::Fun(f) => {
                let ptr = Rc::as_ptr(&f) as usize;
                if self.not_watchable.contains_key(&ptr) || !seen.insert(ptr) {
                    return false;
                }
                let watch =
                    self.ty_needs_watch(&f.param, seen) || self.ty_needs_watch(&f.ret, seen);
                if !watch && !f.has_vars {
                    self.not_watchable.insert(ptr, Ty::Fun(f));
                }
                watch
            }
            Ty::Tuple(t) => {
                let ptr = Rc::as_ptr(&t) as usize;
                if self.not_watchable.contains_key(&ptr) || !seen.insert(ptr) {
                    return false;
                }
                let watch = t.elems.iter().any(|e| self.ty_needs_watch(e, seen));
                if !watch && !t.has_vars {
                    self.not_watchable.insert(ptr, Ty::Tuple(t));
                }
                watch
            }
            Ty::Var(_) | Ty::Unit | Ty::Unknown => false,
        }
    }

    // --- variables and slots

    fn fresh(&mut self) -> Ty {
        Ty::Var(self.new_var(self.level, false, None))
    }

    fn new_var(&mut self, level: u32, rigid: bool, name: Option<Name>) -> u32 {
        self.vars.push(VarCell {
            link: None,
            level,
            rigid,
            name,
        });
        self.vars.len() as u32 - 1
    }

    fn new_slot(&mut self, m: usize) -> u32 {
        self.slots.push(self.slots.len() as u32);
        self.slot_module.push(m);
        self.slot_is_declared_named.push(false);
        self.slots.len() as u32 - 1
    }

    fn find(&mut self, slot: u32) -> u32 {
        let mut slot = slot;
        while self.slots[slot as usize] != slot {
            let parent = self.slots[slot as usize];
            self.slots[slot as usize] = self.slots[parent as usize];
            slot = parent;
        }
        slot
    }

    fn join(&mut self, a: u32, b: u32) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            // The lower one stays the root, so the result does not depend on the order of the joins
            let (low, high) = if a < b { (a, b) } else { (b, a) };
            self.slots[high as usize] = low;
            self.type_changes += 1;
        }
    }

    fn join_target_slot(&mut self, a: u32, b: u32) {
        if a == NO_SLOT || b == NO_SLOT {
            return;
        }
        if self.find(a) != self.find(b) {
            self.joins.push((a, b, self.current));
        }
        self.join(a, b);
    }

    fn prune(&mut self, ty: &Ty) -> Ty {
        if let Ty::Var(v) = ty {
            if let Some(link) = self.vars[*v as usize].link.clone() {
                let pruned = self.prune(&link);
                self.vars[*v as usize].link = Some(pruned.clone());
                return pruned;
            }
        }
        ty.clone()
    }

    fn taint(&mut self) {
        if let (Some(&declaration), Some(current)) = (self.declaration_stack.last(), self.current) {
            self.tainted[declaration].get_or_insert(current);
        }
    }

    /// The type of what the inference cannot type
    fn unknown(&mut self) -> Ty {
        self.taint();
        Ty::Unknown
    }

    // --- unification

    fn unify_or_taint(&mut self, a: &Ty, b: &Ty) {
        if !self.unify(a, b) {
            self.taint();
        }
    }

    fn unify(&mut self, a: &Ty, b: &Ty) -> bool {
        let mut seen = UnifySeen::new();
        self.unify_with(a, b, &mut seen)
    }

    fn unify_with(&mut self, a: &Ty, b: &Ty, seen: &mut UnifySeen) -> bool {
        count_work!("unify step", 1);
        let a = self.prune(a);
        let b = self.prune(b);
        let pair = match (a.address(), b.address()) {
            (Some(pa), Some(pb)) => {
                if pa == pb {
                    return true;
                }
                let key = if pa < pb { (pa, pb) } else { (pb, pa) };
                if let Some(&cached) = seen.pairs.get(&key) {
                    return cached;
                }
                if seen.step() {
                    seen.pairs.insert(key, true);
                    Some(key)
                } else {
                    None
                }
            }
            _ => None,
        };
        let ok = match (&a, &b) {
            (Ty::Unknown, _) | (_, Ty::Unknown) => true,
            (Ty::Var(x), Ty::Var(y)) if x == y => true,
            (Ty::Var(x), _) if !self.vars[*x as usize].rigid => self.bind(*x, &b),
            (_, Ty::Var(y)) if !self.vars[*y as usize].rigid => self.bind(*y, &a),
            (Ty::Con(x), Ty::Con(y)) => {
                if Rc::ptr_eq(x, y) {
                    return true;
                }
                if x.module != y.module || x.name != y.name || x.args.len() != y.args.len() {
                    false
                } else {
                    let mut ok = true;
                    for (p, q) in x.args.iter().zip(y.args.iter()) {
                        ok &= self.unify_with(p, q, seen);
                    }
                    ok
                }
            }
            (Ty::Fun(x), Ty::Fun(y)) => {
                if Rc::ptr_eq(x, y) {
                    return true;
                }
                let params = self.unify_with(&x.param, &y.param, seen);
                self.unify_with(&x.ret, &y.ret, seen) && params
            }
            (Ty::Tuple(x), Ty::Tuple(y)) => {
                if Rc::ptr_eq(x, y) {
                    return true;
                }
                if x.elems.len() != y.elems.len() {
                    false
                } else {
                    let mut ok = true;
                    for (p, q) in x.elems.iter().zip(y.elems.iter()) {
                        ok &= self.unify_with(p, q, seen);
                    }
                    ok
                }
            }
            (Ty::Unit, Ty::Unit) => true,
            (Ty::Record(x), Ty::Record(y)) => {
                if Rc::ptr_eq(x, y) {
                    return true;
                }
                self.unify_records(x, y, seen)
            }
            _ => false,
        };
        if let Some(key) = pair {
            seen.pairs.insert(key, ok);
        }
        ok
    }

    /// Bind `var` to `ty`, unless `ty` holds it, and lower the levels in `ty` to its level
    fn bind(&mut self, var: u32, ty: &Ty) -> bool {
        let level = self.vars[var as usize].level;
        if ty.has_vars() && self.occurs(var, ty, level, &mut Met::new()) {
            return false;
        }
        self.min_bound_var = self.min_bound_var.min(var);
        self.vars[var as usize].link = Some(ty.clone());
        self.type_changes += 1;
        true
    }

    /// Whether `var` occurs in `ty`, lowering the levels of the variables met
    /// to `level`. `visited` holds shared parts walked already, in which it
    /// does not occur.
    fn occurs(&mut self, var: u32, ty: &Ty, level: u32, visited: &mut Met<()>) -> bool {
        if !ty.has_vars() {
            return false;
        }
        count_work!("type step", 1);
        let pruned = self.prune(ty);
        if let Some(address) = pruned.address() {
            if visited.by_address.contains_key(&address) {
                return false;
            }
            if visited.step() {
                visited.by_address.insert(address, ());
            }
        }
        match pruned {
            Ty::Var(v) => {
                if v == var {
                    return true;
                }
                let cell = &mut self.vars[v as usize];
                cell.level = cell.level.min(level);
                false
            }
            Ty::Con(c) => c.has_vars && c.args.iter().any(|t| self.occurs(var, t, level, visited)),
            Ty::Fun(f) => {
                f.has_vars
                    && (self.occurs(var, &f.param, level, visited)
                        || self.occurs(var, &f.ret, level, visited))
            }
            Ty::Tuple(t) => {
                t.has_vars && t.elems.iter().any(|t| self.occurs(var, t, level, visited))
            }
            Ty::Record(r) => {
                r.has_vars
                    && (r
                        .fields
                        .iter()
                        .any(|f| self.occurs(var, &f.ty, level, visited))
                        || r.row
                            .as_ref()
                            .is_some_and(|row| self.occurs(var, row, level, visited)))
            }
            Ty::Unit | Ty::Unknown => false,
        }
    }

    /// Fast lookup of `field_name` in a known record type (closed or already-extended),
    /// avoiding row-record allocation on large records like `FrontendModel`.
    fn lookup_record_field(&mut self, ty: &Ty, field_name: &str) -> Option<(u32, Ty)> {
        let mut current = self.prune(ty);
        loop {
            match current {
                Ty::Record(r) => {
                    if let Ok(idx) = r
                        .fields
                        .binary_search_by(|f| f.name.as_ref().cmp(field_name))
                    {
                        let f = &r.fields[idx];
                        return Some((f.slot, f.ty.clone()));
                    }
                    current = self.prune(r.row.as_ref()?);
                }
                _ => return None,
            }
        }
    }

    /// The fields of a record with those of its row, and what is left of the row:
    /// `Some(var)` for an open record, `None` for a closed one.
    /// Zero-copy when `record.row` is `None` (its `fields` are already sorted).
    fn flatten<'a>(&mut self, record: &'a RecordTy) -> (Cow<'a, [Field]>, Result<Option<u32>, ()>) {
        if record.row.is_none() {
            return (Cow::Borrowed(&record.fields), Ok(None));
        }
        let mut fields = record.fields.clone();
        let mut row = record.row.clone();
        loop {
            match row.map(|r| self.prune(&r)) {
                None => break,
                Some(Ty::Var(v)) => {
                    fields.sort_by(|a, b| a.name.cmp(&b.name));
                    return (Cow::Owned(fields), Ok(Some(v)));
                }
                Some(Ty::Record(inner)) => {
                    // In `{ base | name : T }` the field of the extension wins over one of the base
                    for field in &inner.fields {
                        if !fields.iter().any(|f| f.name == field.name) {
                            fields.push(field.clone());
                        }
                    }
                    row = inner.row.clone();
                }
                Some(_) => {
                    fields.sort_by(|a, b| a.name.cmp(&b.name));
                    return (Cow::Owned(fields), Err(()));
                }
            }
        }
        fields.sort_by(|a, b| a.name.cmp(&b.name));
        (Cow::Owned(fields), Ok(None))
    }

    fn unify_records(&mut self, a: &RecordTy, b: &RecordTy, seen: &mut UnifySeen) -> bool {
        let (fields_a, tail_a) = self.flatten(a);
        let (fields_b, tail_b) = self.flatten(b);
        let mut ok = true;
        let mut only_a = Vec::new();
        let mut only_b = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < fields_a.len() || j < fields_b.len() {
            let order = match (fields_a.get(i), fields_b.get(j)) {
                (Some(x), Some(y)) => x.name.cmp(&y.name),
                (Some(_), None) => std::cmp::Ordering::Less,
                _ => std::cmp::Ordering::Greater,
            };
            match order {
                std::cmp::Ordering::Equal => {
                    let (x, y) = (&fields_a[i], &fields_b[j]);
                    if x.name == self.field {
                        self.join_target_slot(x.slot, y.slot);
                    }
                    ok &= self.unify_with(&x.ty, &y.ty, seen);
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => {
                    only_a.push(fields_a[i].clone());
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    only_b.push(fields_b[j].clone());
                    j += 1;
                }
            }
        }
        let (tail_a, tail_b) = match (tail_a, tail_b) {
            (Ok(a), Ok(b)) => (a, b),
            // A row that the inference lost takes what it is given
            _ => return ok,
        };
        let flexible = |this: &Self, v: u32| !this.vars[v as usize].rigid;
        ok && match (tail_a, tail_b) {
            (None, None) => only_a.is_empty() && only_b.is_empty(),
            (Some(x), None) => {
                only_a.is_empty()
                    && flexible(self, x)
                    && self.bind(x, &record_sorted(only_b, None))
            }
            (None, Some(y)) => {
                only_b.is_empty()
                    && flexible(self, y)
                    && self.bind(y, &record_sorted(only_a, None))
            }
            (Some(x), Some(y)) if x == y => only_a.is_empty() && only_b.is_empty(),
            (Some(x), Some(y)) => match (only_a.is_empty(), only_b.is_empty()) {
                (true, true) => self.unify(&Ty::Var(x), &Ty::Var(y)),
                (false, true) => {
                    flexible(self, y) && self.bind(y, &record_sorted(only_a, Some(Ty::Var(x))))
                }
                (true, false) => {
                    flexible(self, x) && self.bind(x, &record_sorted(only_b, Some(Ty::Var(y))))
                }
                (false, false) => {
                    if !flexible(self, x) || !flexible(self, y) {
                        return false;
                    }
                    let level = self.vars[x as usize].level.min(self.vars[y as usize].level);
                    let rest = Ty::Var(self.new_var(level, false, None));
                    self.bind(x, &record_sorted(only_b, Some(rest.clone())))
                        && self.bind(y, &record_sorted(only_a, Some(rest)))
                }
            },
        }
    }

    // --- schemes

    /// Copy only the parts of `ty` that contain variables in `map`, preserving `Rc` sharing
    /// for all ground or unchanged subtrees. Slots stay as they are.
    fn substitute(&mut self, ty: &Ty, map: &HashMap<u32, Ty>) -> Ty {
        if map.is_empty() || !ty.has_vars() {
            return ty.clone();
        }
        self.substitute_cow(ty, map, &mut Met::new())
            .unwrap_or_else(|| ty.clone())
    }

    /// `ty` with the variables of `map` replaced, `None` where it stays as it
    /// is. `done` holds what shared parts of it became, so that each is
    /// replaced about once and its results share in turn.
    fn substitute_cow(
        &mut self,
        ty: &Ty,
        map: &HashMap<u32, Ty>,
        done: &mut Met<Option<Ty>>,
    ) -> Option<Ty> {
        if !ty.has_vars() {
            return None;
        }
        count_work!("type step", 1);
        let pruned = self.prune(ty);
        let pruned_changed = !matches!((ty, &pruned), (Ty::Var(a), Ty::Var(b)) if a == b)
            && matches!(ty, Ty::Var(_));
        if let Some(address) = pruned.address() {
            let replaced = match done.by_address.get(&address) {
                Some(replaced) => replaced.clone(),
                None => {
                    let replaced = self.substitute_node(pruned.clone(), map, done);
                    if done.step() {
                        done.by_address.insert(address, replaced.clone());
                    }
                    replaced
                }
            };
            return replaced.or_else(|| pruned_changed.then_some(pruned));
        }
        match pruned {
            Ty::Var(v) => map.get(&v).cloned().or(pruned_changed.then_some(Ty::Var(v))),
            other => pruned_changed.then_some(other),
        }
    }

    /// A constructed type with the variables of `map` replaced in its parts,
    /// `None` where none of them changes
    fn substitute_node(
        &mut self,
        pruned: Ty,
        map: &HashMap<u32, Ty>,
        done: &mut Met<Option<Ty>>,
    ) -> Option<Ty> {
        match pruned {
            Ty::Con(c) => {
                if !c.has_vars {
                    return None;
                }
                let mut changed = false;
                let mut new_args: Option<Vec<Ty>> = None;
                for (i, arg) in c.args.iter().enumerate() {
                    if let Some(sub) = self.substitute_cow(arg, map, done) {
                        changed = true;
                        let vec = new_args.get_or_insert_with(|| c.args[..i].to_vec());
                        vec.push(sub);
                    } else if let Some(vec) = &mut new_args {
                        vec.push(arg.clone());
                    }
                }
                if changed {
                    Some(con_named(c.module.clone(), c.name.clone(), new_args.unwrap()))
                } else {
                    None
                }
            }
            Ty::Fun(f) => {
                if !f.has_vars {
                    return None;
                }
                let p = self.substitute_cow(&f.param, map, done);
                let r = self.substitute_cow(&f.ret, map, done);
                if p.is_some() || r.is_some() {
                    Some(fun(
                        p.unwrap_or_else(|| f.param.clone()),
                        r.unwrap_or_else(|| f.ret.clone()),
                    ))
                } else {
                    None
                }
            }
            Ty::Tuple(t) => {
                if !t.has_vars {
                    return None;
                }
                let mut changed = false;
                let mut new_elems: Option<Vec<Ty>> = None;
                for (i, elem) in t.elems.iter().enumerate() {
                    if let Some(sub) = self.substitute_cow(elem, map, done) {
                        changed = true;
                        let vec = new_elems.get_or_insert_with(|| t.elems[..i].to_vec());
                        vec.push(sub);
                    } else if let Some(vec) = &mut new_elems {
                        vec.push(elem.clone());
                    }
                }
                if changed {
                    Some(tuple(new_elems.unwrap()))
                } else {
                    None
                }
            }
            Ty::Record(r) => {
                if !r.has_vars {
                    return None;
                }
                let mut changed = false;
                let mut new_fields: Option<Vec<Field>> = None;
                for (i, f) in r.fields.iter().enumerate() {
                    if let Some(sub) = self.substitute_cow(&f.ty, map, done) {
                        changed = true;
                        let vec = new_fields.get_or_insert_with(|| r.fields[..i].to_vec());
                        vec.push(Field {
                            name: f.name.clone(),
                            ty: sub,
                            slot: f.slot,
                        });
                    } else if let Some(vec) = &mut new_fields {
                        vec.push(f.clone());
                    }
                }
                let new_row = r
                    .row
                    .as_ref()
                    .and_then(|row| self.substitute_cow(row, map, done));
                if changed || new_row.is_some() {
                    let fields = new_fields.unwrap_or_else(|| r.fields.clone());
                    let row = new_row.or_else(|| r.row.clone());
                    Some(record_sorted(fields, row))
                } else {
                    None
                }
            }
            Ty::Var(_) | Ty::Unit | Ty::Unknown => None,
        }
    }

    fn instantiate(&mut self, scheme: &Scheme) -> Ty {
        if scheme.tainted {
            self.taint();
        }
        if scheme.quantified.is_empty() {
            return scheme.ty.clone();
        }
        let map = scheme
            .quantified
            .iter()
            .map(|v| (*v, self.fresh()))
            .collect();
        self.substitute(&scheme.ty, &map)
    }

    /// An instance whose variables are rigid, as the body of an annotated
    /// declaration sees them, with the variables by name
    fn instantiate_rigid(&mut self, scheme: &Scheme) -> (Ty, HashMap<Name, Ty>) {
        if scheme.quantified.is_empty() {
            return (scheme.ty.clone(), HashMap::default());
        }
        let mut map = HashMap::default();
        let mut names = HashMap::default();
        for v in &scheme.quantified {
            let name = self.vars[*v as usize].name.clone();
            let var = Ty::Var(self.new_var(self.level, true, name.clone()));
            if let Some(name) = name {
                names.insert(name, var.clone());
            }
            map.insert(*v, var);
        }
        (self.substitute(&scheme.ty, &map), names)
    }

    fn generalize(&mut self, ty: &Ty, tainted: bool) -> Scheme {
        let mut quantified = Vec::new();
        if ty.has_vars() {
            let mut seen = HashSet::default();
            self.free_vars(ty, &mut quantified, &mut seen, &mut Met::new());
            let level = self.level;
            quantified.retain(|v| self.vars[*v as usize].level > level);
        }
        Scheme {
            quantified,
            ty: ty.clone(),
            tainted,
        }
    }

    /// The free variables of `ty` in the order they are met, `seen` holding
    /// those met already and `visited` shared parts walked already
    fn free_vars(
        &mut self,
        ty: &Ty,
        vars: &mut Vec<u32>,
        seen: &mut HashSet<u32>,
        visited: &mut Met<()>,
    ) {
        if !ty.has_vars() {
            return;
        }
        count_work!("type step", 1);
        let pruned = self.prune(ty);
        if let Some(address) = pruned.address() {
            if visited.by_address.contains_key(&address) {
                return;
            }
            if visited.step() {
                visited.by_address.insert(address, ());
            }
        }
        match pruned {
            Ty::Var(v) => {
                if seen.insert(v) {
                    vars.push(v);
                }
            }
            Ty::Con(c) => {
                if c.has_vars {
                    c.args
                        .iter()
                        .for_each(|t| self.free_vars(t, vars, seen, visited));
                }
            }
            Ty::Fun(f) => {
                if f.has_vars {
                    self.free_vars(&f.param, vars, seen, visited);
                    self.free_vars(&f.ret, vars, seen, visited);
                }
            }
            Ty::Tuple(t) => {
                if t.has_vars {
                    t.elems
                        .iter()
                        .for_each(|t| self.free_vars(t, vars, seen, visited));
                }
            }
            Ty::Record(r) => {
                if r.has_vars {
                    r.fields
                        .iter()
                        .for_each(|f| self.free_vars(&f.ty, vars, seen, visited));
                    if let Some(row) = &r.row {
                        self.free_vars(row, vars, seen, visited);
                    }
                }
            }
            Ty::Unit | Ty::Unknown => {}
        }
    }

    // --- names

    fn is_project(&self, m: usize) -> bool {
        self.modules[m].uri.is_some()
    }

    /// The first module that `visible` accepts among the one that `m` is and
    /// those that it imports, given the import, `None` for `m` itself. With a
    /// qualifier, only imports that answer to it count, and they need not expose the name.
    fn resolve(
        &self,
        m: usize,
        qualifier: Option<&str>,
        last_import_wins: bool,
        visible: impl Fn(&Module, Option<&Import>) -> bool,
    ) -> Option<usize> {
        let module = &self.modules[m];
        if qualifier.is_none() && visible(module, None) {
            return Some(m);
        }
        let imports = module.imports();
        let check = |import: &Import| {
            if qualifier.is_some_and(|q| !import.answers_to(q)) {
                return None;
            }
            let target = self.module_named(m, &import.module)?;
            visible(&self.modules[target], Some(import)).then_some(target)
        };
        if last_import_wins {
            imports.iter().rev().find_map(check)
        } else {
            imports.iter().find_map(check)
        }
    }

    /// The module of this name that `m` imports: one of its own package first,
    /// then one of the project, then one of any package
    fn module_named(&self, m: usize, name: &str) -> Option<usize> {
        let found = self.by_name.get(name)?;
        let package = self.modules[m].package;
        found
            .iter()
            .find(|t| package.is_some() && self.modules[**t].package == package)
            .or_else(|| found.iter().find(|t| self.modules[**t].package.is_none()))
            .or_else(|| found.first())
            .copied()
    }

    fn resolve_value(&self, m: usize, qualifier: Option<&str>, name: &str) -> Option<usize> {
        self.resolve(m, qualifier, false, |module, import| match import {
            None => module.body().values.contains_key(name),
            Some(import) => {
                (qualifier.is_some() || import.exposes_value(name)) && module.exports_value(name)
            }
        })
    }

    /// Two imports can expose types of one name, and the compiler then takes the later one
    fn resolve_type(&self, m: usize, qualifier: Option<&str>, name: &str) -> Option<usize> {
        self.resolve(m, qualifier, true, |module, import| match import {
            None => {
                let body = module.body();
                body.aliases.contains_key(name) || body.unions.contains_key(name)
            }
            Some(import) => {
                (qualifier.is_some() || import.exposes_type(name)) && module.exports_type(name)
            }
        })
    }

    /// The module of a variant, or of a record alias whose name is used as its constructor
    fn resolve_constructor(&self, m: usize, qualifier: Option<&str>, name: &str) -> Option<usize> {
        self.resolve(m, qualifier, false, |module, import| match import {
            None => module.body().variants.contains_key(name) || module.is_record_alias(name),
            Some(import) => {
                let variant = module.body().variants.get(name).is_some_and(|ty| {
                    (qualifier.is_some() || import.exposes_variants_of(ty))
                        && module.exports_variant(name)
                });
                let alias = module.is_record_alias(name)
                    && (qualifier.is_some() || import.exposes_type(name))
                    && module.exports_type(name);
                variant || alias
            }
        })
    }

    fn resolve_operator(&self, m: usize, op: &str) -> Option<(usize, Name, u32, bool)> {
        let target = self.resolve(m, None, false, |module, import| match import {
            None => module.body().operators.contains_key(op),
            Some(import) => import.exposes_operator(op) && module.exports_operator(op),
        })?;
        let operator = self.modules[target].body().operators.get(op)?;
        Some((
            target,
            operator.value.clone(),
            operator.precedence,
            operator.right,
        ))
    }

    // --- types from annotations

    fn convert(
        &mut self,
        m: usize,
        ctx: DeclCtx,
        node: Node,
        vars: &mut TypeVars,
        owner: &Owner,
    ) -> Ty {
        let source = ctx.source;
        let ids = elm_ids();
        let kind_id = node.kind_id();
        if kind_id == ids.k_type_expression {
            let mut types: Vec<Ty> = Vec::new();
            for_each_named_child(node, |c| {
                if is_type_node(c) {
                    types.push(self.convert(m, ctx, c, vars, owner));
                }
            });
            let Some(mut ty) = types.pop() else {
                vars.tainted = true;
                return Ty::Unknown;
            };
            while let Some(param) = types.pop() {
                ty = fun(param, ty);
            }
            ty
        } else if kind_id == ids.k_type_ref {
            let Some(name_node) = child_of_kind_id(node, ids.k_upper_case_qid) else {
                vars.tainted = true;
                return Ty::Unknown;
            };
            let mut args: Vec<Ty> = Vec::new();
            for_each_named_child(node, |c| {
                if is_type_node(c) {
                    args.push(self.convert(m, ctx, c, vars, owner));
                }
            });
            let full = text(name_node, source);
            let (qualifier, name) = split_qualified(full);
            match self.type_named(m, qualifier, name, args) {
                Some((ty, tainted)) => {
                    vars.tainted |= tainted;
                    ty
                }
                None => {
                    vars.tainted = true;
                    Ty::Unknown
                }
            }
        } else if kind_id == ids.k_type_variable {
            self.type_variable(text(node, source), vars)
        } else if kind_id == ids.k_record_type {
            let row = node
                .child_by_field_id(ids.f_base_record)
                .map(|base| self.type_variable(text(base, source), vars));
            let mut fields = Vec::new();
            for_each_field_child(node, ids.f_field_type, |field_type| {
                let (Some(name), Some(ty)) = (
                    field_type.child_by_field_id(ids.f_name),
                    field_type.child_by_field_id(ids.f_type_expression),
                ) else {
                    return;
                };
                let field_name = text(name, source);
                let slot = if field_name == &*self.field {
                    let s = self.new_slot(m);
                    self.declare(m, ctx, name, node, owner, s);
                    s
                } else {
                    NO_SLOT
                };
                let ty = self.convert(m, ctx, ty, vars, owner);
                fields.push(Field {
                    name: field_name.into(),
                    ty,
                    slot,
                });
            });
            record(fields, row)
        } else if kind_id == ids.k_tuple_type {
            if node.child_by_field_id(ids.f_unit_expr).is_some() {
                return Ty::Unit;
            }
            let mut types = Vec::new();
            for_each_field_child(node, ids.f_type_expression, |t| {
                types.push(self.convert(m, ctx, t, vars, owner));
            });
            tuple(types)
        } else if kind_id == ids.k_unit_expr {
            Ty::Unit
        } else {
            vars.tainted = true;
            Ty::Unknown
        }
    }

    fn type_variable(&mut self, name: &str, vars: &mut TypeVars) -> Ty {
        if let Some(ty) = vars.map.get(name) {
            return ty.clone();
        }
        if vars.new_vars == NewVars::Rigid {
            for scope in self.type_scopes.iter().rev() {
                if let Some(ty) = scope.get(name) {
                    return ty.clone();
                }
            }
        }
        let (level, rigid) = match vars.new_vars {
            NewVars::Generic => (GENERIC, false),
            NewVars::Rigid => (self.level, true),
        };
        let var = Ty::Var(self.new_var(level, rigid, Some(name.into())));
        vars.map.insert(name.into(), var.clone());
        var
    }

    /// Note a field of the name asked about in a record type that `owner` declares
    fn declare(
        &mut self,
        m: usize,
        ctx: DeclCtx,
        name: Node,
        container: Node,
        owner: &Owner,
        slot: u32,
    ) {
        if self.is_project(m) {
            if matches!(owner, Owner::Alias(_, _) | Owner::Union(_, _)) {
                self.slot_is_declared_named[slot as usize] = true;
                self.type_changes += 1;
            }
            let rename_has_field = self
                .rename_to
                .as_deref()
                .is_some_and(|new_name| record_has_field(container, ctx.source, new_name));
            self.occurrences.push(Occurrence {
                module: m,
                byte_start: ctx.byte_start(name),
                range: ctx.range_of(name),
                owner: owner.clone(),
                slot,
                declaration: None,
                rename_has_field,
                rename_name_taken: false,
                bound: Vec::new(),
            });
        } else {
            let place = match owner {
                Owner::Alias(module, alias) | Owner::Union(module, alias) => {
                    format!("{module}.{alias}")
                }
                _ => format!("a type of {}", self.modules[m].name),
            };
            self.package_slots.push((slot, place));
        }
    }

    /// The type that a name in an annotation stands for, applied to `args`
    fn type_named(
        &mut self,
        m: usize,
        qualifier: Option<&str>,
        name: &str,
        args: Vec<Ty>,
    ) -> Option<(Ty, bool)> {
        let Some(target) = self.resolve_type(m, qualifier, name) else {
            // The compiler declares `List` itself
            return (name == "List" && matches!(qualifier, None | Some("List")) && args.len() == 1)
                .then(|| (con("List", "List", args), false));
        };
        if self.modules[target].body().aliases.contains_key(name) {
            let template = self.alias_template(target, name)?;
            if template.params.len() != args.len() {
                return None;
            }
            if template.params.is_empty() {
                return Some((template.body.clone(), template.tainted));
            }
            // An alias given the same arguments expands to the same type, which is
            // kept and shared, so that an alias whose body names another alias
            // twice does not double in size at each level. The arguments are kept
            // too, so that no other type takes their addresses.
            let key = (
                target,
                Name::from(name),
                args.iter().map(argument_identity).collect::<Vec<_>>(),
            );
            if let Some((expanded, _)) = self.expansions.get(&key) {
                return Some((expanded.clone(), template.tainted));
            }
            let map = template
                .params
                .iter()
                .copied()
                .zip(args.iter().cloned())
                .collect();
            let body = template.body.clone();
            let expanded = self.substitute(&body, &map);
            self.expansions.insert(key, (expanded.clone(), args));
            return Some((expanded, template.tainted));
        }
        let module = self.modules[target].name.clone();
        Some((con_named(module, name.into(), args), false))
    }

    fn alias_template(&mut self, m: usize, name: &str) -> Option<Rc<Template>> {
        let key = (m, Name::from(name));
        if let Some(found) = self.aliases.get(&key) {
            return found.clone();
        }
        self.aliases.insert(key.clone(), None);
        let span = *self.modules[m].body().aliases.get(name)?;
        let tree = self.decl_tree_for(m, span, &["type_alias_declaration"])?;
        let ctx = tree.ctx(self.modules[m].source(), span);
        let declaration = tree.decl_node(span)?;
        let source = ctx.source;
        let mut vars = TypeVars::new(NewVars::Generic);
        let mut params = Vec::new();
        for param in field_children(declaration, "typeVariable") {
            if let Ty::Var(v) = self.type_variable(text(param, source), &mut vars) {
                params.push(v);
            }
        }
        let owner = Owner::Alias(self.modules[m].name.clone(), name.into());
        let body_node = declaration.child_by_field_name("typeExpression")?;
        let body = self.convert(m, ctx, body_node, &mut vars, &owner);
        // A record alias is also a function that takes its fields in the order they are written
        let constructor = record_type_of(body_node).and_then(|record_node| {
            if record_node.child_by_field_name("baseRecord").is_some() {
                return None;
            }
            Some(
                field_children(record_node, "fieldType")
                    .into_iter()
                    .filter_map(|f| f.child_by_field_name("name"))
                    .map(|n| Name::from(text(n, source)))
                    .collect(),
            )
        });
        let template = Rc::new(Template {
            params,
            body,
            constructor,
            tainted: vars.tainted,
        });
        self.aliases.insert(key, Some(template.clone()));
        self.newly_loaded_aliases
            .push((m, Name::from(name), Rc::clone(&template)));
        Some(template)
    }

    fn union_template(&mut self, m: usize, name: &str) -> Option<Rc<UnionTemplate>> {
        let key = (m, Name::from(name));
        if let Some(found) = self.unions.get(&key) {
            return found.clone();
        }
        self.unions.insert(key.clone(), None);
        let span = *self.modules[m].body().unions.get(name)?;
        let tree = self.decl_tree_for(m, span, &["type_declaration"])?;
        let ctx = tree.ctx(self.modules[m].source(), span);
        let declaration = tree.decl_node(span)?;
        let source = ctx.source;
        let mut vars = TypeVars::new(NewVars::Generic);
        let mut params = Vec::new();
        for param in field_children(declaration, "typeName") {
            if let Ty::Var(v) = self.type_variable(text(param, source), &mut vars) {
                params.push(v);
            }
        }
        let owner = Owner::Union(self.modules[m].name.clone(), name.into());
        let mut variants = HashMap::default();
        for variant in field_children(declaration, "unionVariant") {
            let Some(variant_name) = variant.child_by_field_name("name") else {
                continue;
            };
            let args = named_children(variant)
                .into_iter()
                .filter(|c| is_type_node(*c))
                .map(|c| self.convert(m, ctx, c, &mut vars, &owner))
                .collect();
            variants.insert(Name::from(text(variant_name, source)), args);
        }
        let template = Rc::new(UnionTemplate {
            module: self.modules[m].name.clone(),
            name: name.into(),
            params,
            variants,
            tainted: vars.tainted,
        });
        self.unions.insert(key, Some(template.clone()));
        self.newly_loaded_unions
            .push((m, Name::from(name), Rc::clone(&template)));
        Some(template)
    }

    /// The type of a variant, or of a record alias's constructor
    fn constructor_scheme(&mut self, m: usize, name: &str) -> Option<Scheme> {
        if let Some(type_name) = self.modules[m].body().variants.get(name).cloned() {
            let template = self.union_template(m, &type_name)?;
            let args = template.variants.get(name)?.clone();
            let result = con_named(
                template.module.clone(),
                template.name.clone(),
                template.params.iter().map(|v| Ty::Var(*v)).collect(),
            );
            let ty = args
                .into_iter()
                .rev()
                .fold(result, |ret, arg| fun(arg, ret));
            return Some(Scheme {
                quantified: template.params.clone(),
                ty,
                tainted: template.tainted,
            });
        }
        let template = self.alias_template(m, name)?;
        let order = template.constructor.clone()?;
        let body = self.prune(&template.body);
        let Ty::Record(fields) = &body else {
            return None;
        };
        let mut ty = body.clone();
        for field_name in order.iter().rev() {
            let field = fields.fields.iter().find(|f| &f.name == field_name)?;
            ty = fun(field.ty.clone(), ty);
        }
        Some(Scheme {
            quantified: template.params.clone(),
            ty,
            tainted: template.tainted,
        })
    }

    /// The scheme of a top level value, inferring it first where it has no annotation
    fn value_scheme(&mut self, m: usize, name: &str) -> Option<Rc<Scheme>> {
        let key = (m, Name::from(name));
        match self.values.get(&key) {
            Some(ValueState::Done(scheme)) => return Some(scheme.clone()),
            Some(ValueState::InProgress(ty)) => return Some(Rc::new(Scheme::mono(ty.clone()))),
            None => {}
        }
        let value = self.modules[m].body().values.get(name)?;
        let (annotation_span, declaration_span) = (value.annotation, value.declaration);
        if let Some(ann_span) = annotation_span {
            let tree = self.decl_tree_for(m, ann_span, &["type_annotation", "port_annotation"])?;
            let ctx = tree.ctx(self.modules[m].source(), ann_span);
            let ann_node = tree.decl_node(ann_span)?;
            let ty_node = ann_node.child_by_field_name("typeExpression")?;
            let mut vars = TypeVars::new(NewVars::Generic);
            let ty = self.convert(m, ctx, ty_node, &mut vars, &Owner::Annotation);
            let quantified = vars
                .map
                .values()
                .filter_map(|t| if let Ty::Var(v) = t { Some(*v) } else { None })
                .collect();
            let scheme = Rc::new(Scheme {
                quantified,
                ty,
                tainted: vars.tainted,
            });
            self.values.insert(key, ValueState::Done(scheme.clone()));
            self.newly_loaded_values
                .push((m, Name::from(name), Rc::clone(&scheme)));
            return Some(scheme);
        }
        let decl_span = declaration_span?;
        let tree = self.decl_tree_for(m, decl_span, &["value_declaration"])?;
        let ctx = tree.ctx(self.modules[m].source(), decl_span);
        let declaration = tree.decl_node(decl_span)?;
        self.checked.insert(key.clone());
        let saved = self.enter_top_level();
        self.current = Some(ctx.place(m, declaration));
        let placeholder = self.fresh();
        self.values
            .insert(key.clone(), ValueState::InProgress(placeholder.clone()));
        let index = self.begin_declaration();
        let ty = self.infer_function(m, ctx, declaration, None);
        self.unify_or_taint(&placeholder, &ty);
        let tainted = self.tainted[index].is_some();
        self.declaration_stack.pop();
        self.level = 0;
        let scheme = Rc::new(self.generalize(&ty, tainted));
        self.leave_top_level(saved);
        self.values.insert(key, ValueState::Done(scheme.clone()));
        self.newly_loaded_values
            .push((m, Name::from(name), Rc::clone(&scheme)));
        Some(scheme)
    }

    /// Infer the body of a top level value against its annotation, once
    fn check_value(&mut self, m: usize, name: &str) {
        let key = (m, Name::from(name));
        if self.checked.contains(&key) {
            return;
        }
        let Some(value) = self.modules[m].body().values.get(name) else {
            return;
        };
        let (annotated, declaration_span) = (value.annotation.is_some(), value.declaration);
        if !annotated {
            self.value_scheme(m, name);
            return;
        }
        let Some(decl_span) = declaration_span else {
            return;
        };
        self.checked.insert(key);
        let Some(tree) = self.decl_tree_for(m, decl_span, &["value_declaration"]) else {
            return;
        };
        let Some(scheme) = self.value_scheme(m, name) else {
            self.record_failed_decl(m, decl_span);
            return;
        };
        let ctx = tree.ctx(self.modules[m].source(), decl_span);
        let Some(declaration) = tree.decl_node(decl_span) else {
            return;
        };
        let vars_mark = self.vars.len() as u32;
        let cache_sizes = (
            self.aliases.len(),
            self.unions.len(),
            self.values.len(),
            self.expansions.len(),
        );
        let prev_min_bound = self.min_bound_var;
        self.min_bound_var = u32::MAX;

        let saved = self.enter_top_level();
        let decl_place = ctx.place(m, declaration);
        self.current = Some(decl_place);
        let index = self.begin_declaration();
        if scheme.tainted {
            self.tainted[index] = Some(decl_place);
        }
        let (expected, names) = self.instantiate_rigid(&scheme);
        self.type_scopes.push(names);
        let ty = self.infer_function(m, ctx, declaration, Some(&expected));
        self.unify_or_taint(&ty, &expected);
        self.declaration_stack.pop();
        self.leave_top_level(saved);

        let touched = self.min_bound_var;
        self.min_bound_var = prev_min_bound.min(touched);
        if touched >= vars_mark
            && (
                self.aliases.len(),
                self.unions.len(),
                self.values.len(),
                self.expansions.len(),
            ) == cache_sizes
        {
            self.vars.truncate(vars_mark as usize);
            self.type_changes += 1;
        }
    }

    fn begin_declaration(&mut self) -> usize {
        self.tainted.push(None);
        let index = self.tainted.len() - 1;
        self.declaration_stack.push(index);
        index
    }

    /// A top level declaration sees none of the locals of the one that asked for it
    fn enter_top_level(&mut self) -> TopLevel {
        let saved = TopLevel {
            level: self.level,
            scopes: std::mem::take(&mut self.scopes),
            type_scopes: std::mem::take(&mut self.type_scopes),
            current: self.current.take(),
        };
        self.level = 1;
        saved
    }

    fn leave_top_level(&mut self, saved: TopLevel) {
        self.level = saved.level;
        self.scopes = saved.scopes;
        self.type_scopes = saved.type_scopes;
        self.current = saved.current;
    }

    // --- expressions

    /// The type of a function declaration `f x y = body`, or of a value.
    /// The parameters take their types from `annotation` before the body is
    /// inferred: a parameter whose type is known only after it is built up from
    /// its uses, and each call that is given it then compares all the fields of
    /// its record, which is long for a record of thousands of translations.
    fn infer_function(
        &mut self,
        m: usize,
        ctx: DeclCtx,
        declaration: Node,
        annotation: Option<&Ty>,
    ) -> Ty {
        let Some(body) = declaration.child_by_field_name("body") else {
            return self.unknown();
        };
        self.scopes.push(HashMap::default());
        let mut params = Vec::new();
        let mut annotation = annotation.cloned();
        if let Some(left) = declaration.child_by_field_name("functionDeclarationLeft") {
            for pattern in field_children(left, "pattern") {
                let ty = match annotation.take().map(|ty| self.prune(&ty)) {
                    Some(Ty::Fun(f)) => {
                        annotation = Some(f.ret.clone());
                        f.param.clone()
                    }
                    _ => self.fresh(),
                };
                self.bind_pattern(m, ctx, pattern, &ty);
                params.push(ty);
            }
        }
        let mut ty = self.infer(m, ctx, body);
        self.scopes.pop();
        while let Some(param) = params.pop() {
            ty = fun(param, ty);
        }
        ty
    }

    fn lookup_local(&self, name: &str) -> Option<Local> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
    }

    /// The type of the value `full`, which may be qualified, noting the use of a variable that a record pattern binds
    fn value_type(&mut self, m: usize, ctx: DeclCtx, full: &str, use_node: Node) -> Ty {
        let (qualifier, name) = split_qualified(full);
        if qualifier.is_none() {
            if let Some(local) = self.lookup_local(name) {
                if let Some(binder) = local.binder {
                    self.occurrences[binder].bound.push(ctx.range_of(use_node));
                }
                return self.instantiate(&local.scheme);
            }
        }
        let is_constructor = name.starts_with(|c: char| c.is_uppercase());
        let scheme = if is_constructor {
            let target = self.resolve_constructor(m, qualifier, name);
            if let Some(target) = target {
                if !self.modules[target].body().variants.contains_key(name) && self.is_project(m) {
                    self.constructor_calls
                        .push(((target, Name::from(name)), m, ctx.range_of(use_node)));
                }
            }
            target
                .and_then(|target| self.constructor_scheme(target, name))
                .map(Rc::new)
        } else {
            self.resolve_value(m, qualifier, name)
                .and_then(|target| self.value_scheme(target, name))
        };
        match scheme {
            Some(scheme) => self.instantiate(&scheme),
            None => self.unknown(),
        }
    }

    fn infer(&mut self, m: usize, ctx: DeclCtx, node: Node) -> Ty {
        let outer = self.current.replace(ctx.place(m, node));
        let ty = self.infer_here(m, ctx, node);
        self.current = outer;
        ty
    }

    fn infer_here(&mut self, m: usize, ctx: DeclCtx, node: Node) -> Ty {
        let source = ctx.source;
        let ids = elm_ids();
        let kind_id = node.kind_id();
        if kind_id == ids.k_value_expr {
            let Some(name) = node.child_by_field_id(ids.f_name) else {
                return self.unknown();
            };
            self.value_type(m, ctx, text(name, source), name)
        } else if kind_id == ids.k_function_call_expr {
            let Some(target) = node.child_by_field_id(ids.f_target) else {
                return self.unknown();
            };
            let mut ty = self.infer(m, ctx, target);
            for_each_field_child(node, ids.f_arg, |arg| {
                let arg_ty = self.infer(m, ctx, arg);
                ty = self.apply(&ty, &arg_ty);
            });
            ty
        } else if kind_id == ids.k_field_access_expr {
            let (Some(target), Some(field)) = (
                node.child_by_field_id(ids.f_target),
                last_child_of_kind_id(node, ids.k_lower_case_identifier),
            ) else {
                return self.unknown();
            };
            let target_ty = self.infer(m, ctx, target);
            let field_name = text(field, source);
            let slot = self.use_field(m, ctx, field, node);
            if let Some((existing_slot, existing_ty)) =
                self.lookup_record_field(&target_ty, field_name)
            {
                if field_name == &*self.field {
                    self.join_target_slot(existing_slot, slot);
                }
                return existing_ty;
            }
            let field_ty = self.fresh();
            let taken = Field {
                name: field_name.into(),
                ty: field_ty.clone(),
                slot,
            };
            let row = self.fresh();
            let wanted = record_sorted(vec![taken], Some(row));
            self.unify_or_taint(&target_ty, &wanted);
            field_ty
        } else if kind_id == ids.k_record_expr {
            let mut fields = Vec::new();
            for_each_field_child(node, ids.f_field, |field| {
                let Some(name) = field.child_by_field_id(ids.f_name) else {
                    return;
                };
                let slot = self.use_field(m, ctx, name, node);
                let ty = match field.child_by_field_id(ids.f_expression) {
                    Some(expression) => self.infer(m, ctx, expression),
                    None => self.unknown(),
                };
                fields.push(Field {
                    name: text(name, source).into(),
                    ty,
                    slot,
                });
            });
            match node.child_by_field_id(ids.f_base_record) {
                Some(base) => {
                    let base_name =
                        child_of_kind_id(base, ids.k_lower_case_identifier).unwrap_or(base);
                    let base_ty = self.value_type(m, ctx, text(base_name, source), base_name);
                    let mut remaining = Vec::new();
                    for f in fields {
                        if let Some((existing_slot, existing_ty)) =
                            self.lookup_record_field(&base_ty, &f.name)
                        {
                            if f.name == self.field {
                                self.join_target_slot(existing_slot, f.slot);
                            }
                            self.unify_or_taint(&existing_ty, &f.ty);
                        } else {
                            remaining.push(f);
                        }
                    }
                    if !remaining.is_empty() {
                        let row = self.fresh();
                        self.unify_or_taint(&base_ty, &record(remaining, Some(row)));
                    }
                    base_ty
                }
                None => record(fields, None),
            }
        } else if kind_id == ids.k_list_expr {
            let element = self.fresh();
            for_each_field_child(node, ids.f_expr_list, |item| {
                let ty = self.infer(m, ctx, item);
                self.unify_or_taint(&element, &ty);
            });
            con_named(self.name_list.clone(), self.name_list.clone(), vec![element])
        } else if kind_id == ids.k_string_constant_expr {
            self.ty_string.clone()
        } else if kind_id == ids.k_parenthesized_expr {
            match node.child_by_field_id(ids.f_expression) {
                Some(inner) => self.infer(m, ctx, inner),
                None => self.unknown(),
            }
        } else if kind_id == ids.k_bin_op_expr {
            self.infer_operators(m, ctx, node)
        } else if kind_id == ids.k_number_constant_expr {
            if text(node, source).contains('.') {
                self.ty_float.clone()
            } else {
                self.fresh()
            }
        } else if kind_id == ids.k_anonymous_function_expr {
            self.scopes.push(HashMap::default());
            let mut params = Vec::new();
            for_each_field_child(node, ids.f_param, |pattern| {
                let ty = self.fresh();
                self.bind_pattern(m, ctx, pattern, &ty);
                params.push(ty);
            });
            let mut ty = match node.child_by_field_id(ids.f_expr) {
                Some(body) => self.infer(m, ctx, body),
                None => self.unknown(),
            };
            self.scopes.pop();
            while let Some(param) = params.pop() {
                ty = fun(param, ty);
            }
            ty
        } else if kind_id == ids.k_tuple_expr {
            let mut types = Vec::new();
            for_each_field_child(node, ids.f_expr, |e| {
                types.push(self.infer(m, ctx, e));
            });
            tuple(types)
        } else if kind_id == ids.k_case_of_expr {
            let scrutinee = match node.child_by_field_id(ids.f_expr) {
                Some(expr) => self.infer(m, ctx, expr),
                None => self.unknown(),
            };
            let result = self.fresh();
            for_each_field_child(node, ids.f_branch, |branch| {
                self.scopes.push(HashMap::default());
                if let Some(pattern) = branch.child_by_field_id(ids.f_pattern) {
                    self.bind_pattern(m, ctx, pattern, &scrutinee);
                }
                if let Some(expr) = branch.child_by_field_id(ids.f_expr) {
                    let ty = self.infer(m, ctx, expr);
                    self.unify_or_taint(&result, &ty);
                }
                self.scopes.pop();
            });
            result
        } else if kind_id == ids.k_let_in_expr {
            self.infer_let(m, ctx, node)
        } else if kind_id == ids.k_if_else_expr {
            let parts = field_children(node, "exprList");
            let result = self.fresh();
            let bool_ty = self.ty_bool.clone();
            for (index, part) in parts.iter().enumerate() {
                let ty = self.infer(m, ctx, *part);
                if index % 2 == 0 && index + 1 < parts.len() {
                    self.unify_or_taint(&ty, &bool_ty);
                } else {
                    self.unify_or_taint(&result, &ty);
                }
            }
            result
        } else if kind_id == ids.k_field_accessor_function_expr {
            let Some(field) = child_of_kind_id(node, ids.k_lower_case_identifier) else {
                return self.unknown();
            };
            let (taken, field_ty) = self.record_with(m, ctx, field, node);
            fun(taken, field_ty)
        } else if kind_id == ids.k_negate_expr {
            let mut inner = None;
            for_each_named_child(node, |c| {
                if c.kind_id() != ids.k_operator_identifier {
                    inner = Some(c);
                }
            });
            match inner {
                Some(inner) => self.infer(m, ctx, inner),
                None => self.unknown(),
            }
        } else if kind_id == ids.k_char_constant_expr {
            self.ty_char.clone()
        } else if kind_id == ids.k_unit_expr {
            Ty::Unit
        } else if kind_id == ids.k_operator_as_function_expr {
            match node.child_by_field_id(ids.f_operator) {
                Some(op) => self.operator_type(m, text(op, source)),
                None => self.unknown(),
            }
        } else {
            self.unknown()
        }
    }

    /// The result of applying a function of type `function` to an argument of type `arg`
    fn apply(&mut self, function: &Ty, arg: &Ty) -> Ty {
        let function = self.prune(function);
        if let Ty::Fun(f) = &function {
            self.unify_or_taint(&f.param, arg);
            return f.ret.clone();
        }
        let result = self.fresh();
        let wanted = fun(arg.clone(), result.clone());
        self.unify_or_taint(&function, &wanted);
        result
    }

    fn operator_type(&mut self, m: usize, op: &str) -> Ty {
        let Some((target, value, _, _)) = self.resolve_operator(m, op) else {
            return self.unknown();
        };
        match self.value_scheme(target, &value) {
            Some(scheme) => self.instantiate(&scheme),
            None => self.unknown(),
        }
    }

    /// Operators group by their precedence and associativity, which their packages declare
    fn infer_operators(&mut self, m: usize, ctx: DeclCtx, node: Node) -> Ty {
        let source = ctx.source;
        let ids = elm_ids();
        let mut operands: Vec<Ty> = Vec::new();
        let mut operators: Vec<(Ty, u32, bool)> = Vec::new();
        for_each_field_child(node, ids.f_part, |part| {
            if part.kind_id() != ids.k_operator {
                let ty = self.infer(m, ctx, part);
                operands.push(ty);
                return;
            }
            let op = text(part, source).trim();
            let (precedence, right) = match self.resolve_operator(m, op) {
                Some((_, _, precedence, right)) => (precedence, right),
                None => (9, false),
            };
            while let Some(&(_, top, _)) = operators.last() {
                if top > precedence || top == precedence && !right {
                    self.reduce(&mut operands, &mut operators);
                } else {
                    break;
                }
            }
            let ty = self.operator_type(m, op);
            operators.push((ty, precedence, right));
        });
        while !operators.is_empty() {
            self.reduce(&mut operands, &mut operators);
        }
        operands.pop().unwrap_or(Ty::Unknown)
    }

    fn reduce(&mut self, operands: &mut Vec<Ty>, operators: &mut Vec<(Ty, u32, bool)>) {
        let (op, _, _) = operators.pop().expect("an operator to reduce");
        let (Some(right), Some(left)) = (operands.pop(), operands.pop()) else {
            self.taint();
            operands.push(Ty::Unknown);
            return;
        };
        let partial = self.apply(&op, &left);
        let result = self.apply(&partial, &right);
        operands.push(result);
    }

    /// A use of a field in an expression or a pattern, with a slot of its own when it names `self.field`
    fn use_field(&mut self, m: usize, ctx: DeclCtx, name: Node, container: Node) -> u32 {
        if text(name, ctx.source) == &*self.field {
            let slot = self.new_slot(m);
            let (rename_has_field, rename_name_taken) = match self.rename_to.as_deref() {
                Some(new_name) => (
                    record_has_field(container, ctx.source, new_name),
                    container.kind() == "record_pattern"
                        && name_is_taken(name, ctx.source, new_name, &self.modules[m]),
                ),
                None => (false, false),
            };
            self.occurrences.push(Occurrence {
                module: m,
                byte_start: ctx.byte_start(name),
                range: ctx.range_of(name),
                owner: Owner::Use,
                slot,
                declaration: self.declaration_stack.last().copied(),
                rename_has_field,
                rename_name_taken,
                bound: Vec::new(),
            });
            slot
        } else {
            NO_SLOT
        }
    }

    /// The type of a record with the field that an access at `node` takes, and that field's type
    fn record_with(&mut self, m: usize, ctx: DeclCtx, field: Node, node: Node) -> (Ty, Ty) {
        let ty = self.fresh();
        let taken = Field {
            name: text(field, ctx.source).into(),
            ty: ty.clone(),
            slot: self.use_field(m, ctx, field, node),
        };
        let row = self.fresh();
        (record(vec![taken], Some(row)), ty)
    }

    fn infer_let(&mut self, m: usize, ctx: DeclCtx, node: Node) -> Ty {
        let source = ctx.source;
        let mut annotations: HashMap<Name, Node> = HashMap::default();
        let mut declarations = Vec::new();
        for child in named_children(node) {
            match child.kind() {
                "type_annotation" => {
                    if let (Some(name), Some(ty)) = (
                        child.child_by_field_name("name"),
                        child.child_by_field_name("typeExpression"),
                    ) {
                        annotations.insert(text(name, source).into(), ty);
                    }
                }
                "value_declaration" => declarations.push(child),
                _ => {}
            }
        }
        self.scopes.push(HashMap::default());
        let level = self.level;

        // Annotated bindings are in scope with their annotation from the start
        let mut annotated = Vec::new();
        let mut rest = Vec::new();
        for declaration in &declarations {
            let name = declared_name(*declaration, source);
            match name.and_then(|n| annotations.get(n)) {
                Some(annotation) => {
                    self.level = level + 1;
                    let mut vars = TypeVars::new(NewVars::Rigid);
                    let ty = self.convert(m, ctx, *annotation, &mut vars, &Owner::Annotation);
                    self.level = level;
                    if vars.tainted {
                        self.taint();
                    }
                    let scheme = self.generalize(&ty, vars.tainted);
                    let name = name.expect("an annotated binding has a name");
                    self.bind_local(name.into(), scheme, None);
                    annotated.push((*declaration, ty, vars.map));
                }
                None => rest.push(*declaration),
            }
        }

        // The others in the order of what they use, each group of mutually recursive ones generalized together
        let names: Vec<Vec<&str>> = rest.iter().map(|d| bound_names(*d, source)).collect();
        for group in dependency_groups(&rest, &names, source) {
            self.level = level + 1;
            let mut placeholders = Vec::new();
            for &index in &group {
                if let Some(name) = declared_name(rest[index], source) {
                    let placeholder = self.fresh();
                    self.bind_local(name.into(), Scheme::mono(placeholder.clone()), None);
                    placeholders.push((index, placeholder));
                }
            }
            let mut bound: Vec<(Name, Local)> = Vec::new();
            for &index in &group {
                let declaration = rest[index];
                if let Some(pattern) = declaration.child_by_field_name("pattern") {
                    // A destructuring `( a, b ) = ...`
                    let ty = match declaration.child_by_field_name("body") {
                        Some(body) => self.infer(m, ctx, body),
                        None => Ty::Unknown,
                    };
                    self.scopes.push(HashMap::default());
                    self.bind_pattern(m, ctx, pattern, &ty);
                    let scope = self.scopes.pop().expect("the pattern's scope");
                    let mut scope: Vec<(Name, Local)> = scope.into_iter().collect();
                    scope.sort_by(|a, b| a.0.cmp(&b.0));
                    bound.extend(scope);
                } else {
                    let ty = self.infer_function(m, ctx, declaration, None);
                    if let Some((_, placeholder)) = placeholders.iter().find(|(i, _)| *i == index) {
                        let placeholder = placeholder.clone();
                        self.unify_or_taint(&placeholder, &ty);
                    }
                }
            }
            self.level = level;
            for (index, placeholder) in placeholders {
                if let Some(name) = declared_name(rest[index], source) {
                    let scheme = self.generalize(&placeholder, false);
                    self.bind_local(name.into(), scheme, None);
                }
            }
            for (name, local) in bound {
                let scheme = self.generalize(&local.scheme.ty, false);
                self.bind_local(name, scheme, local.binder);
            }
        }

        for (declaration, expected, names) in annotated {
            self.level = level + 1;
            self.type_scopes.push(names);
            let ty = self.infer_function(m, ctx, declaration, Some(&expected));
            self.unify_or_taint(&ty, &expected);
            self.type_scopes.pop();
            self.level = level;
        }

        let ty = match node.child_by_field_name("body") {
            Some(body) => self.infer(m, ctx, body),
            None => self.unknown(),
        };
        self.scopes.pop();
        ty
    }

    // --- patterns

    fn bind_local(&mut self, name: Name, scheme: Scheme, binder: Option<usize>) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(
                name,
                Local {
                    scheme: Rc::new(scheme),
                    binder,
                },
            );
        }
    }

    fn bind_pattern(&mut self, m: usize, ctx: DeclCtx, node: Node, ty: &Ty) {
        let outer = self.current.replace(ctx.place(m, node));
        self.bind_pattern_here(m, ctx, node, ty);
        self.current = outer;
    }

    fn bind_pattern_here(&mut self, m: usize, ctx: DeclCtx, node: Node, ty: &Ty) {
        let source = ctx.source;
        match node.kind() {
            "pattern" => {
                if let Some(child) = node.child_by_field_name("child") {
                    self.bind_pattern(m, ctx, child, ty);
                }
                if let Some(alias) = node.child_by_field_name("patternAs") {
                    self.bind_local(text(alias, source).into(), Scheme::mono(ty.clone()), None);
                }
            }
            "lower_pattern" => {
                self.bind_local(text(node, source).into(), Scheme::mono(ty.clone()), None)
            }
            "anything_pattern" => {}
            "record_pattern" => {
                let mut remaining = Vec::new();
                for field in field_children(node, "patternList") {
                    let Some(name) = child_of_kind(field, "lower_case_identifier") else {
                        continue;
                    };
                    let field_name = text(name, source);
                    let slot = self.use_field(m, ctx, name, node);
                    let binder = (field_name == &*self.field).then(|| self.occurrences.len() - 1);
                    if let Some((existing_slot, existing_ty)) =
                        self.lookup_record_field(ty, field_name)
                    {
                        if field_name == &*self.field {
                            self.join_target_slot(existing_slot, slot);
                        }
                        self.bind_local(field_name.into(), Scheme::mono(existing_ty), binder);
                    } else {
                        let field_ty = self.fresh();
                        self.bind_local(
                            field_name.into(),
                            Scheme::mono(field_ty.clone()),
                            binder,
                        );
                        remaining.push(Field {
                            name: field_name.into(),
                            ty: field_ty,
                            slot,
                        });
                    }
                }
                if !remaining.is_empty() {
                    let row = self.fresh();
                    self.unify_or_taint(ty, &record(remaining, Some(row)));
                }
            }
            "tuple_pattern" => {
                let parts = field_children(node, "pattern");
                let types: Vec<Ty> = parts.iter().map(|_| self.fresh()).collect();
                self.unify_or_taint(ty, &tuple(types.clone()));
                for (part, part_ty) in parts.into_iter().zip(types) {
                    self.bind_pattern(m, ctx, part, &part_ty);
                }
            }
            "union_pattern" | "nullary_constructor_argument_pattern" => {
                let constructor = node
                    .child_by_field_name("constructor")
                    .or_else(|| child_of_kind(node, "upper_case_qid"));
                let args = field_children(node, "argPattern");
                let mut constructor_ty = match constructor {
                    Some(constructor) => {
                        self.value_type(m, ctx, text(constructor, source), constructor)
                    }
                    None => Ty::Unknown,
                };
                if matches!(constructor_ty, Ty::Unknown) {
                    self.taint();
                }
                for arg in args {
                    let arg_ty = match self.prune(&constructor_ty) {
                        Ty::Fun(f) => {
                            constructor_ty = f.ret.clone();
                            f.param.clone()
                        }
                        Ty::Unknown => Ty::Unknown,
                        _ => {
                            self.taint();
                            constructor_ty = Ty::Unknown;
                            Ty::Unknown
                        }
                    };
                    self.bind_pattern(m, ctx, arg, &arg_ty);
                }
                self.unify_or_taint(ty, &constructor_ty);
            }
            "list_pattern" => {
                let element = self.fresh();
                self.unify_or_taint(ty, &con("List", "List", vec![element.clone()]));
                for part in field_children(node, "part") {
                    self.bind_pattern(m, ctx, part, &element);
                }
            }
            "cons_pattern" => {
                let element = self.fresh();
                let list = con("List", "List", vec![element.clone()]);
                self.unify_or_taint(ty, &list);
                let parts = field_children(node, "part");
                let count = parts.len();
                for (index, part) in parts.into_iter().enumerate() {
                    let part_ty = if index + 1 == count {
                        list.clone()
                    } else {
                        element.clone()
                    };
                    self.bind_pattern(m, ctx, part, &part_ty);
                }
            }
            "string_constant_expr" => self.unify_or_taint(ty, &con("String", "String", Vec::new())),
            "char_constant_expr" => self.unify_or_taint(ty, &con("Char", "Char", Vec::new())),
            "number_constant_expr" => {
                if text(node, source).contains('.') {
                    self.unify_or_taint(ty, &con("Basics", "Float", Vec::new()));
                }
            }
            "unit_expr" => self.unify_or_taint(ty, &Ty::Unit),
            _ => self.taint(),
        }
    }

    // --- the answer

    fn place(&self, occurrence: &Occurrence) -> String {
        self.place_of_range(occurrence.module, occurrence.range)
    }

    fn place_of_range(&self, m: usize, range: Range) -> String {
        let path = url_path(self.modules[m].uri.unwrap_or(""));
        format!(
            "{}:{}:{}",
            path,
            range.start.line + 1,
            range.start.character + 1
        )
    }

    fn plan_rename(
        &mut self,
        uri: &str,
        node_byte: usize,
        new_name: &str,
    ) -> Result<Found<Vec<FieldEdit>>, String> {
        let field = self.field.clone();
        let refusal = |reason: &str| {
            format!("Renaming the field `{field}` is not possible: {reason}. Nothing was changed.")
        };
        let class = self
            .one_record(uri, node_byte)
            .map_err(|reason| refusal(&reason))?;
        let doubt = self.doubt(refusal);

        // The new name must not be one that the records or the bound variables have already
        for &i in &class {
            let o = &self.occurrences[i];
            if o.rename_has_field {
                return Err(format!(
                    "Renaming the field `{field}` to `{new_name}` is not possible: the record at {} already has a field `{new_name}`. Nothing was changed.",
                    self.place(o)
                ));
            }
            if o.rename_name_taken {
                return Err(format!(
                    "Renaming the field `{field}` to `{new_name}` is not possible: the pattern at {} binds a variable `{field}`, and `{new_name}` already exists where it is used. Nothing was changed.",
                    self.place(o)
                ));
            }
        }

        Ok(Found {
            uses: self.places_of(&class),
            doubt,
        })
    }

    /// Every place of the field that belongs to the record of the field at
    /// the node, whatever other records the values pass through
    fn plan_references(
        &mut self,
        uri: &str,
        node_byte: usize,
    ) -> Result<Found<Vec<FieldEdit>>, String> {
        let field = self.field.clone();
        let refusal = |reason: &str| {
            format!("The server cannot list the uses of the field `{field}`: {reason}")
        };
        let class = self
            .class_of(uri, node_byte)
            .map_err(|reason| refusal(&reason))?;
        Ok(Found {
            uses: self.places_of(&class),
            doubt: self.doubt(refusal),
        })
    }

    /// The occurrences and the uses of the variables that they bind, in their order
    fn places_of(&self, class: &[usize]) -> Vec<FieldEdit> {
        let removal = self.uses_of(class);
        let mut edits = removal.fields;
        edits.extend(removal.bound);
        sort_edits(&mut edits);
        edits
    }

    /// The uses that removing the field from its record changes, including
    /// uses of the record alias's constructor whose arguments follow its fields.
    fn plan_removal(&mut self, uri: &str, node_byte: usize) -> Result<Found<FieldRemoval>, String> {
        let field = self.field.clone();
        let refusal = |reason: &str| {
            format!("Removing the field `{field}` is not possible: {reason}. Nothing was changed.")
        };
        let class = self
            .one_record(uri, node_byte)
            .map_err(|reason| refusal(&reason))?;
        let doubt = self.doubt(refusal);
        let mut removal = self.uses_of(&class);
        // The record has one type at most; if it is a record alias whose direct
        // constructor fields include `field`, collect all uses of that constructor
        let alias = class.iter().find_map(|i| match &self.occurrences[*i].owner {
            Owner::Alias(module, name) => {
                Some((self.occurrences[*i].module, module.clone(), name.clone()))
            }
            _ => None,
        });
        if let Some((target_m, module, name)) = alias {
            let order: Option<Vec<String>> = self
                .alias_template(target_m, &name)
                .and_then(|tmpl| tmpl.constructor.clone())
                .map(|fields| fields.into_iter().map(|f| f.to_string()).collect());
            if let Some(fields) = order {
                if fields.iter().any(|f| f.as_str() == field.as_ref()) {
                    removal.constructor_fields = fields;
                    removal.constructor_calls = self
                        .constructor_calls
                        .iter()
                        .filter(|((m, called), _, _)| {
                            self.modules[*m].name == module && *called == name
                        })
                        .filter_map(|(_, m, range)| {
                            Some(FieldEdit {
                                uri: self.modules[*m].uri?.to_string(),
                                range: *range,
                            })
                        })
                        .collect();
                    sort_edits(&mut removal.constructor_calls);
                }
            }
        }
        sort_edits(&mut removal.fields);
        sort_edits(&mut removal.bound);
        Ok(Found {
            uses: removal,
            doubt,
        })
    }

    /// The occurrences of the field in the record of the one at the node,
    /// where that record is the record of a single type of the project
    fn one_record(&mut self, uri: &str, node_byte: usize) -> Result<Vec<usize>, String> {
        let class = self.class_of(uri, node_byte)?;
        let root = self.find(self.occurrences[class[0]].slot);
        for i in 0..self.package_slots.len() {
            if self.find(self.package_slots[i].0) == root {
                return Err(format!(
                    "the record that it belongs to is also a {} of a package, whose field cannot change",
                    self.package_slots[i].1
                ));
            }
        }
        let mut owners: Vec<(String, usize)> = Vec::new();
        for &i in &class {
            if let Owner::Alias(module, name) | Owner::Union(module, name) =
                &self.occurrences[i].owner
            {
                let owner = format!("{module}.{name}");
                if !owners.iter().any(|(known, _)| *known == owner) {
                    owners.push((owner, i));
                }
            }
        }
        if owners.len() > 1 {
            let named: Vec<String> = owners
                .iter()
                .map(|(owner, i)| format!("{owner} at {}", self.place(&self.occurrences[*i])))
                .collect();
            let path = self.joined_at(
                self.occurrences[owners[0].1].slot,
                self.occurrences[owners[1].1].slot,
            );
            let through = if path.is_empty() {
                String::new()
            } else {
                format!(", as at {}", path.join(" and "))
            };
            return Err(format!(
                "the same values pass through records of {}{}, so that their fields have to keep one name",
                named.join(" and "),
                through
            ));
        }
        if owners.is_empty()
            && !class
                .iter()
                .any(|i| self.occurrences[*i].owner == Owner::Annotation)
        {
            return Err("no record type that is written down declares it".to_string());
        }
        Ok(class)
    }

    /// A use that no record claims, in code that the inference could not
    /// type, could be one of any record's, so where there is one no list of
    /// uses is sure
    fn check_sure(&mut self) -> Result<(), String> {
        let roots: Vec<u32> = (0..self.occurrences.len())
            .map(|i| self.find(self.occurrences[i].slot))
            .collect();
        let package_roots: Vec<u32> = (0..self.package_slots.len())
            .map(|i| self.find(self.package_slots[i].0))
            .collect();
        let claimed: HashSet<u32> = (0..self.occurrences.len())
            .filter(|i| self.occurrences[*i].owner != Owner::Use)
            .map(|i| roots[i])
            .chain(package_roots)
            .collect();
        let mut unsure: Vec<usize> = (0..self.occurrences.len())
            .filter(|i| {
                let o = &self.occurrences[*i];
                !claimed.contains(&roots[*i])
                    && o.declaration.is_some_and(|d| self.tainted[d].is_some())
            })
            .collect();
        unsure.sort_by_key(|i| {
            let o = &self.occurrences[*i];
            (
                self.modules[o.module].uri,
                o.range.start.line,
                o.range.start.character,
            )
        });
        if let Some(first) = unsure.first() {
            let occurrence = &self.occurrences[*first];
            let cause = occurrence
                .declaration
                .and_then(|d| self.tainted[d])
                .map(|place| {
                    let raw = self.modules[place.module]
                        .source()
                        .get(place.byte_start..place.byte_end)
                        .unwrap_or("");
                    let snippet: String = raw
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(60)
                        .collect();
                    format!(
                        ", because it could not type `{}` at {}",
                        snippet,
                        self.place_of_range(place.module, place.range)
                    )
                })
                .unwrap_or_default();
            return Err(format!(
                "the server could not tell the type of the record at {}{}, so it cannot say whether that use belongs to the same record{}",
                self.place(occurrence),
                match unsure.len() {
                    1 => String::new(),
                    n => format!(" and at {} more places", n - 1),
                },
                cause
            ));
        }
        if !self.failed_decls.is_empty() {
            let mut blocking: Vec<(usize, DeclSpan, String)> = Vec::new();
            for &(m, span) in &self.failed_decls {
                let slice = self.modules[m]
                    .source()
                    .get(span.start_byte..span.end_byte)
                    .unwrap_or("");
                if contains_ident(slice, &self.field) {
                    blocking.push((m, span, self.field.to_string()));
                } else if let Some((_, alias_name)) = self
                    .constructor_watch
                    .iter()
                    .find(|(wm, alias)| *wm == m && contains_ident(slice, alias))
                {
                    blocking.push((m, span, alias_name.to_string()));
                }
            }
            if !blocking.is_empty() {
                blocking.sort_by_key(|(m, span, _)| {
                    (self.modules[*m].uri, span.start_line, span.start_col)
                });
                let (m, span, mentioned) = &blocking[0];
                let pos = Position::new(span.start_line, span.start_col);
                return Err(format!(
                    "the server could not parse the declaration at {}, which mentions `{}`, so it cannot say whether every use of the field was found",
                    self.place_of_range(*m, Range::new(pos, pos)),
                    mentioned,
                ));
            }
        }
        Ok(())
    }

    /// Why the inference can have missed uses of the field, with the answer that `refusal` makes of it
    fn doubt(&mut self, refusal: impl Fn(&str) -> String) -> Option<Doubt> {
        let reason = self.check_sure().err()?;
        Some(Doubt {
            refusal: refusal(&reason),
            reason,
        })
    }

    /// The occurrences of the field in the record of the one at the node
    fn class_of(&mut self, uri: &str, node_byte: usize) -> Result<Vec<usize>, String> {
        let target = self.occurrence_at(uri, node_byte)?;
        let root = self.find(self.occurrences[target].slot);
        let class: Vec<usize> = (0..self.occurrences.len())
            .filter(|i| self.find(self.occurrences[*i].slot) == root)
            .collect();
        Ok(class)
    }

    fn occurrence_at(&self, uri: &str, node_byte: usize) -> Result<usize, String> {
        self.occurrences
            .iter()
            .position(|o| self.modules[o.module].uri == Some(uri) && o.byte_start == node_byte)
            .ok_or_else(|| "the server could not read the code around it".to_string())
    }

    /// The field in the record type that the one at the node belongs to. Where
    /// values pass through several, it is the one that the fewest joins lead to.
    fn declaration_of(&self, uri: &str, node_byte: usize) -> Result<FieldEdit, String> {
        let start = self.occurrences[self.occurrence_at(uri, node_byte)?].slot;
        // The first occurrence that declares each slot, and the slots that
        // each one was joined with, in the order of the joins
        let mut declared_at: HashMap<u32, &Occurrence> = HashMap::default();
        for o in self.occurrences.iter().filter(|o| o.owner != Owner::Use) {
            declared_at.entry(o.slot).or_insert(o);
        }
        let mut joined: HashMap<u32, Vec<u32>> = HashMap::default();
        for &(a, b, _) in &self.joins {
            joined.entry(a).or_default().push(b);
            if b != a {
                joined.entry(b).or_default().push(a);
            }
        }
        let mut reached = vec![start];
        let mut seen = HashSet::from_iter([start]);
        let mut next = 0;
        while let Some(&slot) = reached.get(next) {
            next += 1;
            if let Some(o) = declared_at.get(&slot) {
                return Ok(FieldEdit {
                    uri: self.modules[o.module].uri.unwrap_or("").to_string(),
                    range: o.range,
                });
            }
            for &other in joined.get(&slot).into_iter().flatten() {
                if seen.insert(other) {
                    reached.push(other);
                }
            }
        }
        Err("no record type of the project declares it".to_string())
    }

    /// The places of the occurrences, and of the variables that their record patterns bind
    fn uses_of(&self, class: &[usize]) -> FieldRemoval {
        let mut removal = FieldRemoval {
            fields: Vec::new(),
            bound: Vec::new(),
            constructor_calls: Vec::new(),
            constructor_fields: Vec::new(),
        };
        for &i in class {
            let o = &self.occurrences[i];
            let uri = self.modules[o.module].uri.unwrap_or("").to_string();
            removal.fields.push(FieldEdit {
                uri: uri.clone(),
                range: o.range,
            });
            for used in &o.bound {
                removal.bound.push(FieldEdit {
                    uri: uri.clone(),
                    range: *used,
                });
            }
        }
        removal
    }

    /// The places in the project where the inference joined the slots that lead from `from` to `to`
    fn joined_at(&self, from: u32, to: u32) -> Vec<String> {
        let mut edges: HashMap<u32, Vec<usize>> = HashMap::default();
        for (index, (a, b, _)) in self.joins.iter().enumerate() {
            edges.entry(*a).or_default().push(index);
            edges.entry(*b).or_default().push(index);
        }
        let mut came_by: HashMap<u32, Option<usize>> = HashMap::from_iter([(from, None)]);
        let mut queue = std::collections::VecDeque::from([from]);
        while let Some(slot) = queue.pop_front() {
            if slot == to {
                break;
            }
            for &edge in edges.get(&slot).into_iter().flatten() {
                let (a, b, _) = self.joins[edge];
                let next = if a == slot { b } else { a };
                if let std::collections::hash_map::Entry::Vacant(entry) = came_by.entry(next) {
                    entry.insert(Some(edge));
                    queue.push_back(next);
                }
            }
        }
        let mut places = Vec::new();
        let mut slot = to;
        while let Some(Some(edge)) = came_by.get(&slot) {
            let (a, b, at) = self.joins[*edge];
            if let Some(place) = at {
                if self.is_project(place.module) {
                    let formatted = self.place_of_range(place.module, place.range);
                    if !places.contains(&formatted) {
                        places.push(formatted);
                    }
                }
            }
            slot = if a == slot { b } else { a };
        }
        places.reverse();
        places.truncate(3);
        places
    }
}

/// In the order of the files and of the places in them, each once
fn sort_edits(edits: &mut Vec<FieldEdit>) {
    edits.sort_by(|a, b| {
        (&a.uri, a.range.start.line, a.range.start.character).cmp(&(
            &b.uri,
            b.range.start.line,
            b.range.start.character,
        ))
    });
    edits.dedup();
}

fn is_type_node(node: Node) -> bool {
    matches!(
        node.kind(),
        "type_expression" | "type_ref" | "type_variable" | "record_type" | "tuple_type"
    )
}

fn split_qualified(full: &str) -> (Option<&str>, &str) {
    match full.rfind('.') {
        Some(dot) => (Some(&full[..dot]), &full[dot + 1..]),
        None => (None, full),
    }
}

/// The record type that a type expression is, through brackets
fn record_type_of(node: Node) -> Option<Node> {
    match node.kind() {
        "record_type" => Some(node),
        "type_expression" => {
            let parts: Vec<Node> = named_children(node)
                .into_iter()
                .filter(|c| is_type_node(*c))
                .collect();
            match parts.as_slice() {
                [only] => record_type_of(*only),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The names that a let declaration binds: its function's, or those of its pattern
pub(crate) fn bound_names<'s>(declaration: Node, source: &'s str) -> Vec<&'s str> {
    if let Some(name) = declared_name(declaration, source) {
        return vec![name];
    }
    let mut names = Vec::new();
    if let Some(pattern) = declaration.child_by_field_name("pattern") {
        collect_pattern_names(pattern, source, &mut names);
    }
    names
}

/// The names that a pattern binds
/// Every variable name bound by a pattern, walked iteratively so deeply nested
/// parenthesized patterns cannot overflow the call stack.
pub(crate) fn collect_pattern_names<'s>(root: Node, source: &'s str, names: &mut Vec<&'s str>) {
    let mut stack = vec![root];
    let mut children_buf = Vec::new();
    while let Some(node) = stack.pop() {
        if node.kind() == "lower_pattern" {
            names.push(text(node, source));
            continue;
        }
        children_buf.clear();
        let mut cursor = node.walk();
        children_buf.extend(node.named_children(&mut cursor));
        for child in children_buf.drain(..).rev() {
            stack.push(child);
        }
    }
}

/// The groups of let declarations that use one another, each after the ones it uses
fn dependency_groups(declarations: &[Node], names: &[Vec<&str>], source: &str) -> Vec<Vec<usize>> {
    let owner_of: HashMap<&str, usize> = names
        .iter()
        .enumerate()
        .flat_map(|(i, names)| names.iter().map(move |n| (*n, i)))
        .collect();
    let uses: Vec<Vec<usize>> = declarations
        .iter()
        .map(|d| {
            let mut used = Vec::new();
            if let Some(body) = d.child_by_field_name("body") {
                collect_uses(body, source, &owner_of, &mut used);
            }
            used.sort_unstable();
            used.dedup();
            used
        })
        .collect();
    strongly_connected(&uses)
}

fn collect_uses(node: Node, source: &str, owner_of: &HashMap<&str, usize>, used: &mut Vec<usize>) {
    match node.kind() {
        "value_expr" | "record_base_identifier" => {
            let name = text(node, source);
            if let Some(&i) = owner_of.get(name) {
                used.push(i);
            }
        }
        _ => {}
    }
    for child in named_children(node) {
        collect_uses(child, source, owner_of, used);
    }
}

/// Tarjan's algorithm, which gives each group after the groups it reaches
fn strongly_connected(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    struct State {
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        next: usize,
        groups: Vec<Vec<usize>>,
    }
    fn visit(v: usize, edges: &[Vec<usize>], s: &mut State) {
        s.index[v] = Some(s.next);
        s.low[v] = s.next;
        s.next += 1;
        s.stack.push(v);
        s.on_stack[v] = true;
        for &w in &edges[v] {
            match s.index[w] {
                None => {
                    visit(w, edges, s);
                    s.low[v] = s.low[v].min(s.low[w]);
                }
                Some(index) if s.on_stack[w] => s.low[v] = s.low[v].min(index),
                _ => {}
            }
        }
        if Some(s.low[v]) == s.index[v] {
            let mut group = Vec::new();
            while let Some(w) = s.stack.pop() {
                s.on_stack[w] = false;
                group.push(w);
                if w == v {
                    break;
                }
            }
            group.sort_unstable();
            s.groups.push(group);
        }
    }
    let n = edges.len();
    let mut state = State {
        index: vec![None; n],
        low: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        next: 0,
        groups: Vec::new(),
    };
    for v in 0..n {
        if state.index[v].is_none() {
            visit(v, edges, &mut state);
        }
    }
    state.groups
}

fn record_has_field(container: Node, source: &str, name: &str) -> bool {
    let fields = match container.kind() {
        "record_type" => field_children(container, "fieldType"),
        "record_expr" => field_children(container, "field"),
        "record_pattern" => {
            return field_children(container, "patternList")
                .into_iter()
                .any(|p| text(p, source) == name)
        }
        _ => return false,
    };
    fields.into_iter().any(|f| {
        f.child_by_field_name("name")
            .is_some_and(|n| text(n, source) == name)
    })
}

/// Whether the code of a text has the name. Many names of fields are words of
/// strings and comments too, as `rounded` is of "rounded-lg".
fn code_names(text: &str, name: &str) -> bool {
    contains_ident(text, name)
        && code_of(text)
            .iter()
            .any(|piece| contains_ident(piece, name))
}

/// Whether `haystack` contains `needle` as a standalone identifier word (not inside a longer identifier).
pub(crate) fn contains_ident(haystack: &str, needle: &str) -> bool {
    count_work!("text read", haystack.len());
    haystack.match_indices(needle).any(|(at, _)| {
        let before_ok = haystack[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let after_ok = haystack[at + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_char(c));
        before_ok && after_ok
    })
}

/// Whether a variable `name` would clash with a name of the module or of the
/// declaration that `node` stands in, which Elm does not let one shadow
fn name_is_taken(node: Node, source: &str, name: &str, module: &Module) -> bool {
    if module.body().values.contains_key(name) {
        return true;
    }
    let mut top = node;
    while let Some(parent) = top.parent() {
        if parent.kind() == "file" {
            break;
        }
        top = parent;
    }
    binds_name(top, source, name)
}

fn binds_name(node: Node, source: &str, name: &str) -> bool {
    if node.kind() == "lower_pattern" && text(node, source) == name {
        return true;
    }
    if node.kind() == "function_declaration_left" {
        if let Some(n) = child_of_kind(node, "lower_case_identifier") {
            if text(n, source) == name {
                return true;
            }
        }
    }
    named_children(node)
        .into_iter()
        .any(|c| binds_name(c, source, name))
}

fn url_path(uri: &str) -> String {
    Url::parse(uri)
        .ok()
        .and_then(|u| u.to_file_path().ok())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| uri.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A few modules of elm/core and elm/browser, with their types and without their code
    const PACKAGE: &[(&str, &str)] = &[
        (
            "Basics.elm",
            "module Basics exposing (Int, Float, Bool(..), identity, always, (++), (|>), (<|), (==), (+))

infix right 0 (<|) = apL
infix left  0 (|>) = apR
infix non   4 (==) = eq
infix right 5 (++) = append
infix left  6 (+)  = add

type Int = Int
type Float = Float
type Bool = True | False

identity : a -> a
always : a -> b -> a
apL : (a -> b) -> a -> b
apR : a -> (a -> b) -> b
eq : a -> a -> Bool
append : appendable -> appendable -> appendable
add : number -> number -> number
",
        ),
        (
            "String.elm",
            "module String exposing (String, fromInt)

type String = String

fromInt : Int -> String
",
        ),
        ("Char.elm", "module Char exposing (Char)\n\ntype Char = Char\n"),
        (
            "List.elm",
            "module List exposing (map, filter, (::))

infix right 5 (::) = cons

cons : a -> List a -> List a
map : (a -> b) -> List a -> List b
filter : (a -> Bool) -> List a -> List a
",
        ),
        (
            "Maybe.elm",
            "module Maybe exposing (Maybe(..), map)

type Maybe a = Just a | Nothing

map : (a -> b) -> Maybe a -> Maybe b
",
        ),
        ("Platform/Cmd.elm", "module Platform.Cmd exposing (Cmd, none)\n\ntype Cmd msg = Cmd\n\nnone : Cmd msg\n"),
        ("Platform/Sub.elm", "module Platform.Sub exposing (Sub)\n\ntype Sub msg = Sub\n"),
        (
            "Browser.elm",
            "module Browser exposing (Document)

import Browser.Internal

type alias Document msg =
    Browser.Internal.Page msg
",
        ),
        (
            "Browser/Internal.elm",
            "module Browser.Internal exposing (Page)

type alias Page msg =
    { title : String, body : List msg }
",
        ),
    ];

    struct Project {
        _packages: tempfile::TempDir,
        package_dir: PathBuf,
        files: Vec<(String, String, Tree)>,
    }

    impl Project {
        fn new(files: &[(&str, &str)]) -> Self {
            let packages = tempfile::tempdir().unwrap();
            for (path, source) in PACKAGE {
                let path = packages.path().join("src").join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, source).unwrap();
            }
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_elm::LANGUAGE.into())
                .unwrap();
            let files = files
                .iter()
                .map(|(path, source)| {
                    let tree = parser.parse(source, None).unwrap();
                    (
                        format!("file:///project/src/{path}"),
                        source.to_string(),
                        tree,
                    )
                })
                .collect();
            Project {
                package_dir: packages.path().to_path_buf(),
                _packages: packages,
                files,
            }
        }

        /// The module `path` and the place of the first `marker` in it
        fn at(&self, path: &str, marker: &str) -> (String, tree_sitter::Point) {
            let uri = format!("file:///project/src/{path}");
            let (_, source, _) = self.files.iter().find(|(u, _, _)| *u == uri).unwrap();
            let offset = source.find(marker).expect("the marker");
            let row = source[..offset].matches('\n').count();
            let column = offset - source[..offset].rfind('\n').map_or(0, |n| n + 1);
            (uri, tree_sitter::Point::new(row, column))
        }

        fn modules(&self) -> Vec<SourceModule<'_>> {
            self.files
                .iter()
                .map(|(uri, source, tree)| SourceModule {
                    uri,
                    source,
                    source_arc: None,
                    tree: Some(tree),
                })
                .collect()
        }

        /// The uses of the field at the first `marker` in `path`, as `path:line:column`
        fn references(&self, path: &str, marker: &str) -> Result<Vec<String>, String> {
            let (uri, point) = self.at(path, marker);
            let edits = field_references(
                &self.modules(),
                std::slice::from_ref(&self.package_dir),
                None,
                None,
                &uri,
                point,
            )
            .expect("a field at the marker")
            .and_then(Found::all)?;
            Ok(places(&edits))
        }

        /// What removing the field at the first `marker` in `path` changes
        fn removal(&self, path: &str, marker: &str) -> Result<FieldRemoval, String> {
            let (uri, point) = self.at(path, marker);
            remove_field(
                &self.modules(),
                std::slice::from_ref(&self.package_dir),
                None,
                None,
                &uri,
                point,
            )
            .expect("a field at the marker")
            .and_then(Found::all)
        }

        /// The places that renaming the field at the first `marker` in `path` changes
        fn renamed_places(&self, path: &str, marker: &str) -> Vec<String> {
            let (uri, point) = self.at(path, marker);
            let edits = rename_field(
                &self.modules(),
                std::slice::from_ref(&self.package_dir),
                None,
                None,
                &uri,
                point,
                "fresh",
            )
            .expect("a field at the marker")
            .and_then(Found::all)
            .unwrap();
            places(&edits)
        }

        /// Rename the field at the first `marker` in `path`, and give each changed file's text
        fn rename(
            &self,
            path: &str,
            marker: &str,
            new_name: &str,
        ) -> Result<Vec<(String, String)>, String> {
            let (uri, point) = self.at(path, marker);
            let edits = rename_field(
                &self.modules(),
                std::slice::from_ref(&self.package_dir),
                None,
                None,
                &uri,
                point,
                new_name,
            )
            .expect("a field at the marker")
            .and_then(Found::all)?;
            let mut changed = Vec::new();
            for (uri, source, _) in &self.files {
                let mut lines: Vec<String> = source.split('\n').map(str::to_string).collect();
                let mut mine: Vec<&FieldEdit> = edits.iter().filter(|e| &e.uri == uri).collect();
                if mine.is_empty() {
                    continue;
                }
                mine.sort_by_key(|e| {
                    std::cmp::Reverse((e.range.start.line, e.range.start.character))
                });
                for edit in mine {
                    let line = &mut lines[edit.range.start.line as usize];
                    line.replace_range(
                        edit.range.start.character as usize..edit.range.end.character as usize,
                        new_name,
                    );
                }
                changed.push((
                    uri.trim_start_matches("file:///project/src/").to_string(),
                    lines.join("\n"),
                ));
            }
            Ok(changed)
        }
    }

    fn places(edits: &[FieldEdit]) -> Vec<String> {
        edits
            .iter()
            .map(|e| {
                format!(
                    "{}:{}:{}",
                    e.uri.trim_start_matches("file:///project/src/"),
                    e.range.start.line + 1,
                    e.range.start.character + 1
                )
            })
            .collect()
    }

    fn text_of<'a>(changed: &'a [(String, String)], path: &str) -> &'a str {
        changed
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, t)| t.as_str())
            .unwrap_or_else(|| panic!("{path} did not change"))
    }

    const ACCOUNT: &str = "module Account exposing (Account, Holder(..), Login)


type alias Account =
    { title : String
    , owner : String
    }


type alias Login =
    { account : Account
    , token : String
    }


type Holder
    = Holds Account
    | Nobody
";

    const ITEM: &str = "module Item exposing (Item, describe)


type alias Item =
    { title : String
    , price : Int
    }


describe : Item -> String
describe item =
    item.title
";

    const OLD_ITEM: &str = "module Old.Item exposing (Item, code)


type alias Item =
    { code : Int
    , title : Int
    }


code : Item -> Int
code item =
    item.code
";

    #[test]
    fn an_alias_of_the_same_name_in_another_module_takes_nothing_and_loses_nothing() {
        let main = "module Main exposing (main)

import Item exposing (Item)
import Old.Item
import Old.Item as Legacy


label : Item -> String
label item =
    item.title


old : Old.Item.Item -> Int
old item =
    item.title


legacy : Legacy.Item -> Int
legacy item =
    item.title


main : String
main =
    label { title = \"Lamp\", price = 3 } ++ Item.describe { title = \"Desk\", price = 9 }
";
        // Each HashMap of a run gets other keys, so an answer that hung on their order would vary here
        for _ in 0..20 {
            let project = Project::new(&[
                ("Item.elm", ITEM),
                ("Old/Item.elm", OLD_ITEM),
                ("Main.elm", main),
            ]);
            let changed = project.rename("Item.elm", "title", "heading").unwrap();
            let main = text_of(&changed, "Main.elm");
            assert!(main.contains("label item =\n    item.heading"), "{main}");
            assert!(main.contains("old item =\n    item.title"), "{main}");
            assert!(main.contains("legacy item =\n    item.title"), "{main}");
            assert_eq!(main.matches("heading").count(), 3, "{main}");
            assert!(changed.iter().all(|(path, _)| path != "Old/Item.elm"));
        }
    }

    #[test]
    fn a_record_update_of_another_record_in_a_case_branch_stays() {
        let tile = "module Tile exposing (Tile, show)


type alias Tile =
    { title : String
    , size : Int
    }


show : Tile -> String
show tile =
    tile.title
";
        let draft = "module Draft exposing (Draft, Msg(..), update)


type alias Draft =
    { title : String
    , saved : Bool
    }


type Msg
    = Retitle String
    | Clean


update : Msg -> Draft -> Draft
update msg draft =
    case msg of
        Retitle title ->
            change (\\current -> { current | title = title }) draft

        Clean ->
            { draft | saved = True }


change : (Draft -> Draft) -> Draft -> Draft
change edit draft =
    edit draft
";
        let main = "module Main exposing (main)

import Draft
import Tile


main : String
main =
    Tile.show { title = \"Lamp\", size = 3 } ++ (Draft.update (Draft.Retitle \"T\") { title = \"\", saved = False }).title
";
        let project = Project::new(&[("Tile.elm", tile), ("Draft.elm", draft), ("Main.elm", main)]);
        let changed = project.rename("Tile.elm", "title", "heading").unwrap();
        assert!(changed.iter().all(|(path, _)| path != "Draft.elm"));
        let main = text_of(&changed, "Main.elm");
        assert!(main.contains("Tile.show { heading = \"Lamp\""));
        assert!(main.contains("{ title = \"\", saved = False }).title"));
    }

    #[test]
    fn a_record_pattern_on_a_record_type_without_an_alias_stays() {
        let main = "module Main exposing (main)

import Account exposing (Account)


plain : { title : String, size : Int } -> String
plain { title } =
    title


named : Account -> String
named { title } =
    title


main : String
main =
    plain { title = \"a\", size = 1 } ++ named { title = \"b\", owner = \"c\" }
";
        let project = Project::new(&[("Account.elm", ACCOUNT), ("Main.elm", main)]);
        let changed = project.rename("Account.elm", "title", "heading").unwrap();
        let main = text_of(&changed, "Main.elm");
        assert!(main.contains("plain { title } =\n    title"), "{main}");
        assert!(main.contains("named { heading } =\n    heading"), "{main}");
        assert!(
            main.contains("plain { title = \"a\", size = 1 } ++ named { heading = \"b\""),
            "{main}"
        );
    }

    #[test]
    fn a_record_built_from_a_pattern_without_an_alias_keeps_the_pattern() {
        let notice = "module Notice exposing (Notice, fromPayload)


type alias Notice =
    { title : String
    , action : String
    }


fromPayload : { title : String, action : String } -> Notice
fromPayload { title, action } =
    { title = title
    , action = action
    }
";
        let project = Project::new(&[("Notice.elm", notice)]);
        let changed = project.rename("Notice.elm", "action", "verb").unwrap();
        let notice = text_of(&changed, "Notice.elm");
        assert!(
            notice.contains("{ title : String, action : String } -> Notice"),
            "{notice}"
        );
        assert!(
            notice.contains("fromPayload { title, action } ="),
            "{notice}"
        );
        assert!(notice.contains(", verb = action"), "{notice}");
    }

    #[test]
    fn a_generic_function_that_one_alias_passes_through_is_renamed_with_it() {
        let main = "module Main exposing (main)

import Account exposing (Account)


titleOf : { a | title : String } -> String
titleOf record =
    record.title


main : Account -> String
main account =
    titleOf account
";
        let project = Project::new(&[("Account.elm", ACCOUNT), ("Main.elm", main)]);
        let changed = project.rename("Account.elm", "title", "heading").unwrap();
        let main = text_of(&changed, "Main.elm");
        assert!(main.contains("{ a | heading : String }"), "{main}");
        assert!(main.contains("record.heading"), "{main}");
    }

    #[test]
    fn a_record_that_a_package_declares_is_refused() {
        let page = "module Page exposing (Page, view)

import Browser


type alias Page =
    { title : String
    }


view : Page -> Browser.Document msg
view page =
    { title = page.title, body = [] }


asPage : Browser.Document msg -> Page
asPage document =
    document
";
        let project = Project::new(&[("Page.elm", page)]);
        let refusal = project.rename("Page.elm", "title", "heading").unwrap_err();
        assert!(refusal.contains("Browser.Internal.Page"), "{refusal}");
    }

    #[test]
    fn a_use_in_code_that_cannot_be_typed_is_refused_with_its_place() {
        let main = "module Main exposing (main)

import Account exposing (Account)
import Unknown


main : Account -> String
main account =
    (Unknown.get account).title
";
        let project = Project::new(&[("Account.elm", ACCOUNT), ("Main.elm", main)]);
        let refusal = project
            .rename("Account.elm", "title", "heading")
            .unwrap_err();
        assert!(refusal.contains("not possible"), "{refusal}");
        assert!(refusal.contains("Main.elm:9:"), "{refusal}");
        let refusal = project.references("Account.elm", "title").unwrap_err();
        assert!(refusal.contains("cannot list the uses"), "{refusal}");
        assert!(refusal.contains("Main.elm:9:"), "{refusal}");
    }

    #[test]
    fn uses_across_three_modules_through_qualified_names_and_aliases() {
        let store = "module Data.Store exposing (Store, empty, accounts)

import Account exposing (Account)


type alias Store =
    { items : List Account
    }


empty : Store
empty =
    { items = [] }


accounts : Store -> List Account
accounts store =
    store.items
";
        let main = "port module Main exposing (main)

import Account
import Data.Store as S


port send : String -> Cmd msg


titles : S.Store -> List String
titles store =
    S.accounts store
        |> List.filter (\\a -> a.owner == \"me\")
        |> List.map .title


first : S.Store -> String
first store =
    case S.accounts store of
        { title } :: _ ->
            title

        [] ->
            \"\"


nested : { inner : { account : Account.Account } } -> String
nested record =
    record.inner.account.title


main : String
main =
    first S.empty
";
        let project = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Data/Store.elm", store),
            ("Main.elm", main),
        ]);
        let changed = project.rename("Account.elm", "title", "heading").unwrap();
        let main = text_of(&changed, "Main.elm");
        assert!(main.contains("List.map .heading"), "{main}");
        assert!(
            main.contains("{ heading } :: _ ->\n            heading"),
            "{main}"
        );
        assert!(main.contains("record.inner.account.heading"), "{main}");
    }

    #[test]
    fn a_let_function_used_on_two_aliases_keeps_them_apart() {
        let other = "module Other exposing (Other)


type alias Other =
    { title : String
    }
";
        let main = "module Main exposing (main)

import Account exposing (Account)
import Other exposing (Other)


main : Account -> Other -> ( Account, Other )
main account other =
    let
        same x =
            x
    in
    ( same account, same other )


show : Other -> String
show other =
    other.title
";
        let project = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Other.elm", other),
            ("Main.elm", main),
        ]);
        let changed = project.rename("Account.elm", "title", "heading").unwrap();
        assert!(changed
            .iter()
            .all(|(path, _)| path != "Main.elm" && path != "Other.elm"));
    }

    #[test]
    fn an_alias_takes_the_place_of_the_module_name_as_qualifier() {
        // `Pile` here is the alias of Shelf. The module Pile answers to `Heap` only.
        let pile = "module Pile exposing (Pile(..), toList)


type Pile k v
    = Pile (List ( k, v ))


toList : Pile k v -> List ( k, v )
toList (Pile items) =
    items
";
        let shelf = "module Shelf exposing (Shelf(..), toList)


type Shelf k v
    = Shelf (List ( k, v ))
    | Bare


toList : Shelf k v -> List ( k, v )
toList shelf =
    case shelf of
        Shelf items ->
            items

        Bare ->
            []
";
        let main = "module Main exposing (Item, Store, firstTitles, isBare, titles)

import Pile as Heap
import Shelf as Pile


type alias Item =
    { title : String }


type alias Store =
    { items : Pile.Shelf Int Item }


titles : Store -> List String
titles store =
    Pile.toList store.items |> List.map (\\( _, item ) -> item.title)


firstTitles : Pile.Shelf Int { title : String } -> List String
firstTitles shelf =
    List.map (\\( _, entry ) -> entry.title) (Pile.toList shelf)


isBare : Store -> Bool
isBare store =
    case store.items of
        Pile.Bare ->
            True

        Pile.Shelf _ ->
            False
";
        let project = Project::new(&[("Pile.elm", pile), ("Shelf.elm", shelf), ("Main.elm", main)]);
        let changed = project
            .rename("Main.elm", "title : String }", "heading")
            .unwrap();
        let main = text_of(&changed, "Main.elm");
        assert!(main.contains("{ heading : String }"), "{main}");
        assert!(main.contains("item.heading"), "{main}");
        assert!(
            main.contains("entry.title"),
            "another record keeps its field:\n{main}"
        );
    }

    #[test]
    fn an_alias_of_a_custom_type_leaves_its_name_to_the_variant_imported() {
        // Only a record alias is a constructor, so `Ticket "x"` is the variant of Tickets
        let tickets = "module Tickets exposing (Ticket(..))


type Ticket
    = Ticket String
";
        let main = "module Main exposing (Request, make)

import Tickets exposing (Ticket(..))


type alias Ticket =
    Tickets.Ticket


type alias Request =
    { ticket : Ticket
    , title : String
    }


make title =
    { ticket = Ticket \"x\", title = title }


label request =
    request.title
";
        let project = Project::new(&[("Tickets.elm", tickets), ("Main.elm", main)]);
        let changed = project
            .rename("Main.elm", "title : String", "heading")
            .unwrap();
        let main = text_of(&changed, "Main.elm");
        assert!(main.contains("heading : String"), "{main}");
    }

    #[test]
    fn a_new_name_that_the_record_has_already_is_refused() {
        let project = Project::new(&[("Account.elm", ACCOUNT)]);
        let refusal = project.rename("Account.elm", "title", "owner").unwrap_err();
        assert!(refusal.contains("already"), "{refusal}");
    }

    /// Uses of `title` of Account in every shape the rename covers, beside an
    /// alias Other whose field has the same name
    const SHAPES: &str = "module Main exposing (main)

import Account as Acc exposing (Account, Holder(..), Login)
import Other exposing (Other)


chained : Login -> String
chained login =
    login.account.title


caseBranch : Holder -> String
caseBranch holder =
    case holder of
        Holds account ->
            account.title

        Nobody ->
            \"\"


lambda : List Account -> List String
lambda accounts =
    List.map (\\account -> account.title) accounts


accessor : List Acc.Account -> List String
accessor accounts =
    List.map .title accounts


lambdaPattern : List Account -> List String
lambdaPattern accounts =
    List.map (\\{ title } -> title) accounts


letBound : Login -> String
letBound login =
    let
        account =
            login.account
    in
    account.title


updated : Account -> Account
updated account =
    { account | title = \"x\" }


otherTitle : Other -> String
otherTitle other =
    other.title


piped : List Login -> List String
piped logins =
    logins |> List.map .account |> List.map (\\a -> a.title ++ \"!\")


retitled : Account -> Account
retitled account =
    let
        rename new =
            { account | title = new }
    in
    rename \"x\"


main : String
main =
    chained { account = { title = \"Savings\", owner = \"Ada\" }, token = \"\" }
";

    const OTHER: &str = "module Other exposing (Other)


type alias Other =
    { title : String
    , size : Int
    }
";

    #[test]
    fn references_of_a_field_are_the_places_that_its_rename_changes() {
        let project = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Other.elm", OTHER),
            ("Main.elm", SHAPES),
        ]);
        let from_alias = project.references("Account.elm", "title").unwrap();
        assert_eq!(from_alias, project.renamed_places("Account.elm", "title"));
        // The field, chained, case, lambda, accessor, pattern and its variable, let, update, piped,
        // update in a let's function, literal
        assert_eq!(from_alias.len(), 12, "{from_alias:?}");
        assert!(from_alias
            .iter()
            .all(|place| !place.starts_with("Other.elm")));
        assert!(
            !from_alias.contains(&"Main.elm:53:11".to_string()),
            "{from_alias:?}"
        );
        // From a use, the same places
        assert_eq!(
            project
                .references("Main.elm", "title\n\n\ncaseBranch")
                .unwrap(),
            from_alias
        );
        let other = project.references("Other.elm", "title").unwrap();
        assert_eq!(other, vec!["Main.elm:53:11", "Other.elm:5:7"]);
    }

    #[test]
    fn records_that_values_pass_through_together_share_references_and_keep_their_field() {
        let main = "module Main exposing (main)

import Account exposing (Account)
import Other exposing (Other)


titleOf : { a | title : String } -> String
titleOf record =
    record.title


main : Account -> Other -> String
main account other =
    titleOf account ++ titleOf other
";
        let project = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Other.elm", OTHER),
            ("Main.elm", main),
        ]);
        let found = project.references("Account.elm", "title").unwrap();
        assert_eq!(
            found,
            vec![
                "Account.elm:5:7",
                "Main.elm:7:17",
                "Main.elm:9:12",
                "Other.elm:5:7"
            ]
        );
        let rename = project.rename("Account.elm", "title", "heading");
        let removal = project.removal("Account.elm", "title");
        for refusal in [rename.unwrap_err(), removal.unwrap_err()] {
            assert!(refusal.contains("not possible"), "{refusal}");
            assert!(refusal.contains("Other.Other"), "{refusal}");
        }
    }

    #[test]
    fn a_removal_takes_the_fields_and_the_variables_that_patterns_bind() {
        let project = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Other.elm", OTHER),
            ("Main.elm", SHAPES),
        ]);
        let removal = project.removal("Account.elm", "title").unwrap();
        let mut all = places(&removal.fields);
        all.extend(places(&removal.bound));
        all.sort();
        let mut renamed = project.renamed_places("Account.elm", "title");
        renamed.sort();
        assert_eq!(all, renamed);
        assert_eq!(places(&removal.bound), vec!["Main.elm:34:29"]);
    }

    #[test]
    fn a_removal_from_an_alias_reports_its_constructor_calls() {
        let main = "module Main exposing (main)

import Account exposing (Account)


main : Account
main =
    Account.Account \"Savings\" \"Ada\"
";
        let project = Project::new(&[("Account.elm", ACCOUNT), ("Main.elm", main)]);
        let removal = project.removal("Account.elm", "title").unwrap();
        assert_eq!(removal.constructor_fields, vec!["title", "owner"]);
        assert_eq!(places(&removal.constructor_calls), vec!["Main.elm:8:5"]);
    }

    #[test]
    fn scoped_inference_catches_extensible_helper_in_separate_module_without_field_in_bridge() {
        let helper = "module Helper exposing (getTitle)


getTitle : { a | title : String } -> String
getTitle r =
    r.title
";
        let bridge = "module Bridge exposing (showAccount)

import Account exposing (Account)
import Helper


showAccount : Account -> String
showAccount account =
    Helper.getTitle account
";
        let other_user = "module OtherUser exposing (showOther)

import Helper
import Other exposing (Other)


showOther : Other -> String
showOther other =
    Helper.getTitle other
";
        // Without OtherUser, Helper is renamed along with Account even though Bridge never mentions `title`
        let alone = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Helper.elm", helper),
            ("Bridge.elm", bridge),
        ]);
        let changed = alone.rename("Account.elm", "title", "heading").unwrap();
        let helper_after = text_of(&changed, "Helper.elm");
        assert!(helper_after.contains("{ a | heading : String }"), "{helper_after}");
        assert!(helper_after.contains("r.heading"), "{helper_after}");

        // With OtherUser (which does not import Account), both records flow through Helper.getTitle -> refused
        let both = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Other.elm", OTHER),
            ("Helper.elm", helper),
            ("Bridge.elm", bridge),
            ("OtherUser.elm", other_user),
        ]);
        let err = both.rename("Account.elm", "title", "heading").unwrap_err();
        assert!(err.contains("Other.Other"), "{err}");
    }

    #[test]
    fn scoped_inference_follows_two_hop_unannotated_wrapper_chain() {
        let helper = "module Helper exposing (getTitle)


getTitle r =
    r.title
";
        let mid = "module Mid exposing (wrap)

import Helper


wrap r =
    Helper.getTitle r
";
        let main = "module Main exposing (show)

import Account exposing (Account)
import Mid


show : Account -> String
show account =
    Mid.wrap account
";
        let project = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Helper.elm", helper),
            ("Mid.elm", mid),
            ("Main.elm", main),
        ]);
        let changed = project.rename("Account.elm", "title", "heading").unwrap();
        let helper_after = text_of(&changed, "Helper.elm");
        assert!(helper_after.contains("r.heading"), "{helper_after}");
    }

    #[test]
    fn scoped_inference_follows_extensible_record_type_alias() {
        let titled = "module Titled exposing (Titled, show)


type alias Titled a =
    { a | title : String }


show : Titled a -> String
show r =
    r.title
";
        let mid = "module Mid exposing (label)

import Titled exposing (Titled)


label : Titled a -> String
label r =
    Titled.show r
";
        let main = "module Main exposing (run)

import Account exposing (Account)
import Mid


run : Account -> String
run account =
    Mid.label account
";
        let project = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Titled.elm", titled),
            ("Mid.elm", mid),
            ("Main.elm", main),
        ]);
        let refs = project.references("Account.elm", "title").unwrap();
        assert!(refs.iter().any(|p| p == "Account.elm:5:7"), "{refs:?}");
        assert!(refs.iter().any(|p| p == "Titled.elm:5:11"), "{refs:?}");
        assert!(refs.iter().any(|p| p == "Titled.elm:10:7"), "{refs:?}");
        let err = project.rename("Account.elm", "title", "heading").unwrap_err();
        assert!(err.contains("Titled.Titled"), "{err}");
    }

    #[test]
    fn scoped_inference_catches_unannotated_literal_unified_in_fieldless_caller() {
        let maker = "module Maker exposing (make)


make () =
    { title = \"Savings\", owner = \"Ada\" }
";
        let main = "module Main exposing (main)

import Account exposing (Account)
import Maker


main : () -> Account
main () =
    Maker.make ()
";
        let project = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Maker.elm", maker),
            ("Main.elm", main),
        ]);
        let changed = project.rename("Account.elm", "title", "heading").unwrap();
        let maker_after = text_of(&changed, "Maker.elm");
        assert!(maker_after.contains("{ heading = \"Savings\""), "{maker_after}");
    }

    #[test]
    fn scoped_inference_catches_same_shape_closed_records_unified_without_field_name() {
        let a = "module Alpha exposing (Alpha)


type alias Alpha =
    { title : String }
";
        let b = "module Beta exposing (Beta)


type alias Beta =
    { title : String }
";
        let bridge = "module Bridge exposing (both)

import Alpha exposing (Alpha)
import Beta exposing (Beta)


both : Alpha -> Beta -> List Alpha
both x y =
    [ x, y ]
";
        let project = Project::new(&[
            ("Alpha.elm", a),
            ("Beta.elm", b),
            ("Bridge.elm", bridge),
        ]);
        let err = project.rename("Alpha.elm", "title", "heading").unwrap_err();
        assert!(err.contains("Beta.Beta"), "{err}");
    }

    #[test]
    fn field_definition_resolves_through_caller_for_unannotated_helper() {
        let helper = "module Helper exposing (getTitle)


getTitle r =
    r.title
";
        let main = "module Main exposing (show)

import Account exposing (Account)
import Helper


show : Account -> String
show account =
    Helper.getTitle account
";
        let project = Project::new(&[
            ("Account.elm", ACCOUNT),
            ("Helper.elm", helper),
            ("Main.elm", main),
        ]);
        let (uri, point) = project.at("Helper.elm", "title");
        let found = field_definition(
            &project.modules(),
            std::slice::from_ref(&project.package_dir),
            None,
            None,
            &uri,
            point,
        )
        .expect("definition should resolve through caller");
        assert!(found.uri.ends_with("Account.elm"), "{}", found.uri);
        assert_eq!(found.range.start.line, 4);
    }

    /// A project whose shared `Ui` module has `helpers` functions that take an
    /// anonymous record with the field `label`, and whose `pages` modules each
    /// call all of them, with the alias `Types.Entry` that declares `label` too
    fn helpers_project(helpers: usize, pages: usize) -> Project {
        let ui = (0..helpers)
            .map(|k| format!("helper{k} : {{ label : String, onPress : Int }} -> String\nhelper{k} config =\n    config.label\n"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let ui = format!("module Ui exposing (..)\n\n\n{ui}");
        let calls = (0..helpers)
            .map(|k| format!(" ++ Ui.helper{k} {{ label = \"{k}\", onPress = {k} }}"))
            .collect::<String>();
        let page = |i: usize| {
            format!(
                "module Page{i} exposing (view)\n\nimport Types exposing (Entry)\nimport Ui\n\n\nview : Entry -> String\nview entry =\n    entry.label{calls}\n"
            )
        };
        let types = "module Types exposing (Entry)\n\n\ntype alias Entry =\n    { label : String, id : Int }\n";
        let mut files: Vec<(String, String)> = vec![
            ("Types.elm".to_string(), types.to_string()),
            ("Ui.elm".to_string(), ui),
        ];
        files.extend((0..pages).map(|i| (format!("Page{i}.elm"), page(i))));
        project_of(files)
    }

    /// A record of `size` translations that the top-level view, and an annotated
    /// one that its `let` declares, give to `size` functions each
    fn translations_project(size: usize) -> Project {
        let fields: Vec<String> = (0..size).map(|i| format!("text{i} : String")).collect();
        let texts = format!(
            "module Texts exposing (..)\n\n\ntype alias Translations =\n    {{ {} }}\n\n\nshow : Translations -> String\nshow t =\n    t.text0\n",
            fields.join(", ")
        );
        let calls = |t: &str| vec![format!("show {t}"); size].join(" ++ ");
        let page = format!(
            "module Page exposing (view)\n\nimport Texts exposing (Translations, show)\nimport Types exposing (Entry)\n\n\nview : Translations -> Entry -> String\nview t entry =\n    let\n        inner : Translations -> String\n        inner u =\n            u.text1 ++ {}\n    in\n    t.text1 ++ entry.label ++ inner t ++ {}\n",
            calls("u"),
            calls("t")
        );
        let types = "module Types exposing (Entry)\n\n\ntype alias Entry =\n    { label : String, id : Int }\n\n\nnew : Entry\nnew =\n    { label = \"\", id = 0 }\n\n\nname : Entry -> String\nname entry =\n    entry.label\n";
        project_of(vec![
            ("Types.elm".to_string(), types.to_string()),
            ("Texts.elm".to_string(), texts),
            ("Page.elm".to_string(), page),
        ])
    }

    /// The uses of the field at `marker` in `path`, with the work counted
    /// meanwhile by kind. Runs on this thread, whose count that is.
    fn references_counting_work(
        project: &Project,
        path: &str,
        marker: &str,
    ) -> (usize, HashMap<&'static str, usize>) {
        let (uri, point) = project.at(path, marker);
        let modules = project.modules();
        let start_idx = modules.iter().position(|m| m.uri == uri).unwrap();
        let module = &modules[start_idx];
        let node = module
            .tree
            .unwrap()
            .root_node()
            .descendant_for_point_range(point, point)
            .unwrap();
        let field = field_name_at(node, module.source).unwrap().to_string();
        WORK.with(|work| work.borrow_mut().clear());
        let store = LazyStore::new(
            &modules,
            std::slice::from_ref(&project.package_dir),
            None,
            None,
        );
        let mut inference = Inference::new(&store, &field, None);
        inference.run_scoped(&uri, node.start_byte(), RunMode::FieldClass);
        let found = inference.plan_references(&uri, node.start_byte()).unwrap();
        (found.uses.len(), WORK.with(|work| work.borrow().clone()))
    }

    #[test]
    fn the_helpers_of_a_shared_module_do_not_make_each_importer_read_once_per_helper() {
        let project = helpers_project(30, 10);
        let size: usize = project
            .files
            .iter()
            .map(|(_, source, _)| source.len())
            .sum();
        let (uses, work) = references_counting_work(&project, "Types.elm", "label");
        let read = work.get("text read").copied().unwrap_or_default();
        // The declaration and the access of each page
        assert_eq!(uses, 11);
        // Each module is read a few times at most, whatever the number of
        // helpers. Reading each page once for each helper was 60 times the
        // size of the project here, and grew with the size of the project
        // times the number of helpers.
        assert!(
            read <= 10 * size,
            "read {read} bytes of a project of {size} bytes"
        );
    }

    /// A project of files written by `files`, each a path and a text
    fn project_of(files: Vec<(String, String)>) -> Project {
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, s)| (p.as_str(), s.as_str()))
            .collect();
        Project::new(&files)
    }

    /// `Types.Entry`, `n` modules that declare a record of its shape, a shared
    /// module that imports them all with a chain of `n` helpers that take any
    /// record with the field, and `n` pages that import the shared module
    fn same_shape_project(n: usize) -> Project {
        let mut files = vec![(
            "Types.elm".to_string(),
            "module Types exposing (Entry)\n\n\ntype alias Entry =\n    { label : String, id : Int }\n".to_string(),
        )];
        for i in 0..n {
            files.push((
                format!("Rec{i}.elm"),
                format!("module Rec{i} exposing (R)\n\n\ntype alias R =\n    {{ label : String, id : Int }}\n"),
            ));
        }
        let imports: String = (0..n).map(|i| format!("import Rec{i}\n")).collect();
        let chain: String = (0..n)
            .map(|i| match i {
                0 => "f0 r =\n    r.label\n\n\n".to_string(),
                _ => format!("f{i} r =\n    f{} r\n\n\n", i - 1),
            })
            .collect();
        let last = n - 1;
        files.push((
            "Shared.elm".to_string(),
            format!("module Shared exposing (..)\n\n{imports}import Types exposing (Entry)\n\n\n{chain}show : Entry -> String\nshow entry =\n    f{last} entry\n\n\nother : Rec0.R -> String\nother r =\n    f{last} r\n"),
        ));
        for i in 0..n {
            files.push((
                format!("Page{i}.elm"),
                format!("module Page{i} exposing (view)\n\nimport Shared\nimport Types exposing (Entry)\n\n\nview : Entry -> String\nview entry =\n    Shared.show entry ++ entry.label\n"),
            ));
        }
        project_of(files)
    }

    /// `Types.User`, a module of `n` helpers on `{ name : String }`, and `n`
    /// pages that each call five of them
    fn hub_project(n: usize) -> Project {
        let mut files = vec![(
            "Types.elm".to_string(),
            "module Types exposing (User)\n\n\ntype alias User =\n    { name : String, age : Int }\n".to_string(),
        )];
        let helpers: String = (0..n)
            .map(|k| format!("h{k} : {{ name : String }} -> String\nh{k} r =\n    r.name\n\n\n"))
            .collect();
        files.push((
            "Hub.elm".to_string(),
            format!("module Hub exposing (..)\n\n\n{helpers}"),
        ));
        for p in 0..n {
            let calls: Vec<String> = (0..5)
                .map(|k| format!("Hub.h{} {{ name = user.name }}", (p * 5 + k) % n))
                .collect();
            files.push((
                format!("Page{p}.elm"),
                format!("module Page{p} exposing (view)\n\nimport Hub\nimport Types exposing (User)\n\n\nview : User -> String\nview user =\n    {}\n", calls.join(" ++ ")),
            ));
        }
        project_of(files)
    }

    /// `Types.Card`, `n` pages with a model that takes a message type and a
    /// view to a `Browser.Document`, and a main module whose model holds every
    /// page's and whose helpers call every page's view
    fn page_models_project(n: usize) -> Project {
        let mut files = vec![(
            "Types.elm".to_string(),
            "module Types exposing (Card)\n\n\ntype alias Card =\n    { title : String, body : String }\n".to_string(),
        )];
        let fields: String = (0..10).map(|k| format!("    , f{k} : Int\n")).collect();
        for i in 0..n {
            files.push((
                format!("Page{i}.elm"),
                format!("module Page{i} exposing (PageModel, view)\n\nimport Browser\nimport Types exposing (Card)\n\n\ntype alias PageModel msg =\n    {{ card : Card\n    , msg : Maybe msg\n{fields}    }}\n\n\nview : PageModel msg -> Browser.Document msg\nview model =\n    {{ title = model.card.title, body = [] }}\n"),
            ));
        }
        let imports: String = (0..n).map(|i| format!("import Page{i}\n")).collect();
        let pages: Vec<String> = (0..n)
            .map(|i| format!("page{i} : Page{i}.PageModel msg"))
            .collect();
        let views: Vec<String> = (0..n)
            .map(|i| format!("Page{i}.view model.page{i}"))
            .collect();
        let helpers: String = (0..5)
            .map(|k| format!("helper{k} : FrontendModel msg -> List (Browser.Document msg)\nhelper{k} model =\n    [ {} ]\n\n\n", views.join(", ")))
            .collect();
        files.push((
            "Main.elm".to_string(),
            format!("module Main exposing (..)\n\nimport Browser\n{imports}\n\ntype alias FrontendModel msg =\n    {{ {}\n    }}\n\n\n{helpers}", pages.join("\n    , ")),
        ));
        project_of(files)
    }

    /// Aliases that each name the one before twice, `depth` deep, under a
    /// record with `title`, and a chain of `depth` values that each pair the
    /// one before
    fn shared_types_project(depth: usize) -> Project {
        let aliases: String = (1..=depth)
            .map(|i| {
                format!(
                    "type alias L{i} a =\n    {{ left : L{} a, right : L{} a }}\n\n\n",
                    i - 1,
                    i - 1
                )
            })
            .collect();
        let pairs: String = (1..=depth)
            .map(|i| format!("v{i} =\n    pair v{}\n\n\n", i - 1))
            .collect();
        project_of(vec![(
            "Types.elm".to_string(),
            format!("module Types exposing (..)\n\n\ntype alias L0 a =\n    {{ leaf : a }}\n\n\n{aliases}type alias Root =\n    {{ title : String, tree : L{depth} Int }}\n\n\ntitleOf : Root -> String\ntitleOf root =\n    root.title\n\n\npair x =\n    ( x, x )\n\n\nv0 =\n    1\n\n\n{pairs}withTitle =\n    {{ title = \"x\", payload = v{depth} }}\n"),
        )])
    }

    /// The work of `kind` that the references of the field at `marker` in
    /// `path` take in the projects that `project` makes at two sizes, with
    /// the number of uses at each
    fn growth(
        project: impl Fn(usize) -> Project,
        sizes: (usize, usize),
        path: &str,
        marker: &str,
        kind: &str,
    ) -> ((usize, usize), (usize, usize)) {
        let measure = |size| {
            let (uses, work) = references_counting_work(&project(size), path, marker);
            (uses, work.get(kind).copied().unwrap_or_default())
        };
        (measure(sizes.0), measure(sizes.1))
    }

    /// That the work of `kind` grows by `bound` times at most from the
    /// smaller project to the larger, and the number of uses as expected
    fn assert_growth(
        ((small_uses, small), (large_uses, large)): ((usize, usize), (usize, usize)),
        uses: (usize, usize),
        bound: usize,
    ) {
        assert_eq!((small_uses, large_uses), uses);
        assert!(
            small > 0 && large <= bound * small,
            "{small} grew to {large}"
        );
    }

    /// `Types.Entry`, `n` modules that each declare a distinct record of its
    /// shape, a shared module that loads every one of them via typed helpers,
    /// and `n` pages that import both `Shared` and `Types`
    fn many_same_shape_slots_project(n: usize) -> Project {
        let mut files = vec![(
            "Types.elm".to_string(),
            "module Types exposing (Entry)\n\n\ntype alias Entry =\n    { label : String, id : Int }\n".to_string(),
        )];
        for i in 0..n {
            files.push((
                format!("Rec{i}.elm"),
                format!("module Rec{i} exposing (R)\n\n\ntype alias R =\n    {{ label : String, id : Int }}\n"),
            ));
        }
        let imports: String = (0..n).map(|i| format!("import Rec{i}\n")).collect();
        let others: String = (0..n)
            .map(|i| format!("other{i} : Rec{i}.R -> Int\nother{i} r =\n    r.id\n\n\n"))
            .collect();
        files.push((
            "Shared.elm".to_string(),
            format!("module Shared exposing (..)\n\n{imports}import Types exposing (Entry)\n\n\nshow : Entry -> String\nshow entry =\n    entry.label\n\n\n{others}"),
        ));
        for i in 0..n {
            files.push((
                format!("Page{i}.elm"),
                format!("module Page{i} exposing (view)\n\nimport Shared\nimport Types exposing (Entry)\n\n\nview : Entry -> String\nview entry =\n    Shared.show entry ++ entry.label\n"),
            ));
        }
        project_of(files)
    }

    #[test]
    fn same_shaped_records_are_reached_once_for_all_rounds_of_the_inference() {
        // Three times the modules once took 27 times the steps, as each round
        // of the inference walked the imports again from every module
        let growth = growth(
            same_shape_project,
            (6, 18),
            "Types.elm",
            "label",
            "module step",
        );
        assert_growth(growth, (9, 21), 12);
    }

    #[test]
    fn many_same_shape_slots_grow_linearly() {
        // Four times the distinct same-shape slots and pages once took ~11x
        // steps in ShapeReach::count when every slot re-walked shared importers
        let growth = growth(
            many_same_shape_slots_project,
            (10, 40),
            "Types.elm",
            "label",
            "module step",
        );
        assert_growth(growth, (12, 42), 6);
    }

    #[test]
    fn the_helpers_of_a_module_are_looked_for_in_each_importer_once() {
        // Twice the helpers and the pages once took four times the lookups,
        // one for each helper in each page
        let growth = growth(hub_project, (20, 40), "Types.elm", "name", "word lookup");
        assert_growth(growth, (101, 201), 3);
    }

    #[test]
    fn a_type_is_told_to_need_watching_once_while_nothing_changes() {
        // Twice the pages once took four times the steps, as each page's view
        // made the helpers of Main ask again of a type the size of all pages
        let growth = growth(
            page_models_project,
            (10, 20),
            "Types.elm",
            "title",
            "watch step",
        );
        assert_growth(growth, (11, 21), 3);
    }

    #[test]
    fn a_record_given_to_many_functions_is_compared_by_its_annotation() {
        // Twice the texts and the calls once took four times the steps, as
        // each call given the translations compared all of their fields again
        let growth = growth(
            translations_project,
            (50, 100),
            "Types.elm",
            "label",
            "unify step",
        );
        assert_growth(growth, (4, 4), 3);
    }

    #[test]
    fn a_type_that_shares_its_parts_is_walked_once_for_each_part() {
        // Twice the depth once took 1,000 times the steps, a part for each
        // path to it. Both depths make walks long enough to remember parts.
        let growth = growth(
            shared_types_project,
            (10, 20),
            "Types.elm",
            "title :",
            "type step",
        );
        assert_growth(growth, (2, 2), 8);
    }

    #[test]
    fn a_module_spells_a_name_where_its_code_holds_it_as_a_word() {
        let source = "module Kart exposing (..)\n\n-- onlyInComment and élan\nimport Html exposing (text)\n\n\nview : { a | title : String } -> String\nview r =\n    r.title ++ \"title_x\" ++ titleOf r\n\n\n{- block onlyInBlock -}\ncafé : Int\ncafé =\n    ñame_2 + 1\n\n\nñame_2 =\n    2\n";
        // Each name with the declarations that spell it, None where nothing does
        let expected: [(&str, Option<&[usize]>); 17] = [
            ("title", Some(&[0, 1])),
            ("titleOf", Some(&[1])),
            ("view", Some(&[0, 1])),
            ("r", Some(&[1])),
            ("café", Some(&[2, 3])),
            ("ñame_2", Some(&[3, 4])),
            ("1", Some(&[3])),
            ("text", Some(&[])),
            ("Html", Some(&[])),
            ("title_x", None),
            ("élan", None),
            ("onlyInBlock", None),
            ("missing", None),
            ("itle", None),
            ("titl", None),
            // No words, which are looked for as they are
            ("a | title", Some(&[0])),
            ("++", Some(&[1])),
        ];
        let sources = [SourceModule {
            uri: "file:///Kart.elm",
            source,
            source_arc: None,
            tree: None,
        }];
        let store = LazyStore::new(&sources, &[], None, None);
        let module = Module::project("file:///Kart.elm", source, None, &store).unwrap();
        let entries = scan_elm_decls(source).unwrap().entries;
        // Asked often enough, the module gathers its words; the answers stay
        for round in 0..2 * READS_BEFORE_WORDS {
            for (name, declarations) in expected {
                assert_eq!(
                    module.spells(name),
                    declarations.is_some(),
                    "{name} in round {round}"
                );
                let expected = declarations.unwrap_or_default().iter();
                let expected: Vec<usize> =
                    expected.map(|at| entries[*at].span.start_byte).collect();
                let found = module.declarations_spelling(name);
                let found: Vec<usize> = found.iter().map(|d| d.span.start_byte).collect();
                assert_eq!(found, expected, "{name} in round {round}");
            }
        }
        assert!(module.words.get().is_some());
    }

    #[test]
    fn qualified_value_reference_still_refuses_shared_record_rename() {
        let project = Project::new(&[
            ("A.elm", "module A exposing (A)\n\ntype alias A = { title : () }\n"),
            (
                "C.elm",
                "module C exposing (title)\n\ntype alias Secret = { title : () }\n\ntitle : Secret\ntitle = { title = () }\n",
            ),
            (
                "B.elm",
                "module B exposing (..)\n\nimport A exposing (A)\nimport C\n\nf : A\nf = C.title\n",
            ),
        ]);
        let err = project.rename("A.elm", "title", "heading").unwrap_err();
        assert!(
            err.contains("C.Secret"),
            "expected refusal naming C.Secret, got: {err}"
        );
    }

    #[test]
    fn parenthesized_record_alias_updates_constructor_calls_on_removal() {
        let project = Project::new(&[(
            "A.elm",
            "module A exposing (..)\n\ntype alias A = ({ title : String, y : Int })\n\nf = A \"x\" 1\n",
        )]);
        let removal = project.removal("A.elm", "title").unwrap();
        assert_eq!(removal.fields.len(), 1);
        assert_eq!(removal.constructor_calls.len(), 1);
    }

    #[test]
    fn declaration_after_inline_block_comment_keeps_exact_columns() {
        let project = Project::new(&[(
            "A.elm",
            "module A exposing (..)\n\ntype alias A = { title : () }\n\n{- x -} f = (A ()).title\n\ng = 1\n",
        )]);
        let renamed = project.rename("A.elm", "title", "heading").unwrap();
        assert_eq!(renamed.len(), 1);
        assert!(
            renamed[0].1.contains("{- x -} f = (A ()).heading"),
            "unexpected rename result:\n{}",
            renamed[0].1
        );
    }

    #[test]
    fn top_level_function_named_effect_keeps_its_field_uses() {
        let project = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (Model)\n\ntype alias Model = { count : Int, other : Int }\n",
            ),
            (
                "Effect.elm",
                "module Effect exposing (effect)\n\nimport Types exposing (Model)\n\neffect : Model -> Int\neffect model = model.count\n",
            ),
        ]);
        let renamed = project.rename("Types.elm", "count", "total").unwrap();
        assert_eq!(renamed.len(), 2);
        assert!(renamed.iter().any(|(p, s)| p.ends_with("Effect.elm") && s.contains("model.total")));
        let removal = project.removal("Types.elm", "count").unwrap();
        assert_eq!(removal.fields.len(), 2);
    }

    #[test]
    fn declaration_after_parse_error_in_preparsed_file_still_updates_field_uses() {
        // A parse error in an earlier declaration can swallow subsequent
        // declarations in a whole-file tree; per-declaration slicing must
        // still update clean declarations that follow.
        let project = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (Model)\n\ntype alias Model = { count : Int }\n",
            ),
            (
                "Page.elm",
                "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    (case x of\n        _ -> x\n\ntwo : Model -> Int\ntwo model =\n    model.count\n\nthree : Model -> Model\nthree model =\n    { model | count = 1 }\n",
            ),
        ]);
        let renamed = project
            .rename("Types.elm", "count", "total")
            .expect("clean declarations after unrelated parse error should rename cleanly");
        let page = renamed
            .iter()
            .find(|(p, _)| p.ends_with("Page.elm"))
            .expect("Page.elm must be updated");
        assert!(page.1.contains("model.total"), "{}", page.1);
        assert!(page.1.contains("{ model | total = 1 }"), "{}", page.1);
    }

    #[test]
    fn parse_error_inside_declaration_mentioning_field_refuses() {
        // Parse error inside a declaration spelling `count` must refuse all field ops.
        let inline_err = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (Model)\n\ntype alias Model = { count : Int, other : Int }\n",
            ),
            (
                "Page.elm",
                "module Page exposing (..)\n\nimport Types exposing (Model)\n\none : Model -> { a : Model -> Model, b : Int }\none x =\n    { a = (\\p ->\n            case p of\n                _ -> p))\n    , b = x.count\n    }\n\ntwo : Model -> Int\ntwo model =\n    model.count\n",
            ),
        ]);
        assert!(
            inline_err.rename("Types.elm", "count", "total").is_err(),
            "parse error inside field-using declaration must refuse rename"
        );
        assert!(
            inline_err.removal("Types.elm", "count").is_err(),
            "parse error inside field-using declaration must refuse removal"
        );
        assert!(
            inline_err.references("Types.elm", "count").is_err(),
            "parse error inside field-using declaration must refuse references"
        );

        // `(case ... _ -> 2)) + x.count` leaves `+ x.count` in an ERROR sibling node.
        let sibling_err = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (Model)\n\ntype alias Model = { count : Int, other : Int }\n",
            ),
            (
                "Page.elm",
                "module Page exposing (..)\n\nimport Types exposing (Model)\n\none : Model -> Int\none x =\n    (case x.other of\n        0 -> 1\n        _ -> 2))\n        + x.count\n\ntwo : Model -> Int\ntwo model =\n    model.count\n",
            ),
        ]);
        assert!(
            sibling_err.rename("Types.elm", "count", "total").is_err(),
            "ERROR sibling spelling field must refuse rename"
        );
        assert!(
            sibling_err.removal("Types.elm", "count").is_err(),
            "ERROR sibling spelling field must refuse removal"
        );
        assert!(
            sibling_err.references("Types.elm", "count").is_err(),
            "ERROR sibling spelling field must refuse references"
        );

        // Headerless broken type alias `type alias = { count : Int }` must enter
        // `error_spans` in the tree-sitter fallback and refuse rather than drop.
        let broken_alias = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (Model)\n\ntype alias Model = { count : Int, other : Int }\n",
            ),
            (
                "Broken.elm",
                "module Broken exposing (..)\n\nimport Types exposing (Model)\n\ntype alias = { count : Int }\n\nuse : Model -> Int\nuse m = m.count\n",
            ),
        ]);
        assert!(
            broken_alias.rename("Types.elm", "count", "total").is_err(),
            "headerless broken type alias spelling field must refuse rename"
        );
        assert!(
            broken_alias.removal("Types.elm", "count").is_err(),
            "headerless broken type alias spelling field must refuse removal"
        );
    }

    #[test]
    fn function_named_infix_does_not_silently_drop_field_uses() {
        // Elm accepts top-level values named `infix`, which must either be
        // updated completely or refused, never silently omitted.
        let project = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (Model)\n\ntype alias Model = { count : Int, other : Int }\n",
            ),
            (
                "Use.elm",
                "module Use exposing (infix)\n\nimport Types exposing (Model)\n\ninfix : Model -> Int\ninfix model = model.count\n",
            ),
        ]);
        // Tree-sitter-elm cannot parse a value literally named `infix`, so
        // both rename and removal must refuse rather than silently dropping `model.count`.
        assert!(
            project.rename("Types.elm", "count", "total").is_err(),
            "rename must refuse when `infix` cannot be parsed cleanly"
        );
        assert!(
            project.removal("Types.elm", "count").is_err(),
            "removal must refuse when `infix` cannot be parsed cleanly"
        );
    }

    #[test]
    fn removal_refuses_broken_declaration_calling_record_constructor() {
        // A broken declaration calling `Model` (bare, qualified, or partially
        // applied) without spelling `count` must refuse `remove_field`.
        let types =
            "module Types exposing (Model)\n\ntype alias Model = { count : Int, other : Int }\n";
        let cases = [
            (
                "bare",
                "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    (case x of\n        _ -> identity))\n        (Model 1 x)\n\ntwo : Model -> Int\ntwo model = model.count\n",
            ),
            (
                "qualified",
                "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    (case x of\n        _ -> identity))\n        (Types.Model 1 x)\n\ntwo : Model -> Int\ntwo model = model.count\n",
            ),
            (
                "partial",
                "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    (case x of\n        _ -> identity))\n        (Model 1)\n\ntwo : Model -> Int\ntwo model = model.count\n",
            ),
        ];
        for (label, page) in cases {
            let project = Project::new(&[("Types.elm", types), ("Page.elm", page)]);
            assert!(
                project.removal("Types.elm", "count").is_err(),
                "{label} constructor in broken declaration must refuse removal"
            );
        }
    }

    #[test]
    fn unifying_independently_instantiated_shared_aliases_grows_linearly() {
        let make = |depth: usize| {
            let aliases: String = (1..=depth)
                .map(|i| {
                    format!(
                        "type alias L{i} a =\n    {{ left : L{} a, right : L{} a }}\n\n\n",
                        i - 1,
                        i - 1
                    )
                })
                .collect();
            project_of(vec![(
                "Types.elm".to_string(),
                format!(
                    "module Types exposing (..)\n\n\ntype alias L0 a =\n    {{ leaf : a }}\n\n\n{aliases}type alias A =\n    {{ title : String, tree : L{depth} Int }}\n\n\ntype alias B =\n    {{ title : String, tree : L{depth} Int }}\n\n\njoin : A -> B\njoin a =\n    let\n        _ =\n            a.title\n    in\n    a\n"
                ),
            )])
        };
        let growth = growth(make, (10, 20), "Types.elm", "title :", "unify step");
        assert_growth(growth, (3, 3), 6);
    }

    #[test]
    fn unifying_shared_aliases_with_constructed_arguments_grows_linearly() {
        // Constructed wrapper arguments (`List a`, `(a, a)`, and `{ val : a }`)
        // must share expansions structurally rather than blowing up exponentially.
        for wrapper in ["(List a)", "( a, a )", "{ val : a }"] {
            let make = |depth: usize| {
                let aliases: String = (1..=depth)
                    .map(|i| {
                        format!(
                            "type alias L{i} a =\n    {{ left : L{} {wrapper}, right : L{} {wrapper} }}\n\n\n",
                            i - 1,
                            i - 1
                        )
                    })
                    .collect();
                project_of(vec![(
                    "Types.elm".to_string(),
                    format!(
                        "module Types exposing (..)\n\n\ntype alias L0 a =\n    {{ leaf : a }}\n\n\n{aliases}type alias A =\n    {{ title : String, tree : L{depth} Int }}\n\n\ntype alias B =\n    {{ title : String, tree : L{depth} Int }}\n\n\njoin : A -> B\njoin a =\n    let\n        _ =\n            a.title\n    in\n    a\n"
                    ),
                )])
            };
            let g = growth(make, (10, 20), "Types.elm", "title :", "unify step");
            assert_growth(g, (3, 3), 6);
        }

        // Soundness: two distinct target-field record arguments (`{ title : a }`)
        // carry distinct slot IDs and must NOT be merged by `ArgKey::Record`.
        let distinct = Project::new(&[(
            "Types.elm",
            "module Types exposing (..)\n\ntype alias Box a = { val : a }\n\ntype alias Pair = { left : Box { title : String }, right : Box { title : String } }\n\nreadLeft : Pair -> String\nreadLeft p = p.left.val.title\n\nreadRight : Pair -> String\nreadRight p = p.right.val.title\n",
        )]);
        let renamed = distinct.rename("Types.elm", "title : String }", "heading").unwrap();
        let src = &renamed[0].1;
        assert!(src.contains("left : Box { heading : String }"), "{src}");
        assert!(src.contains("right : Box { title : String }"), "{src}");
        assert!(src.contains("p.left.val.heading"), "{src}");
        assert!(src.contains("p.right.val.title"), "{src}");
    }

    #[test]
    fn scoped_inference_catches_private_helpers_and_aliases_in_dependencies() {
        // Trigger A: dependency exports `getTitle` delegating to private `inner r = r.title`
        let proj_a = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (User)\n\ntype alias User = { title : String, id : Int }\n",
            ),
            (
                "Helper.elm",
                "module Helper exposing (getTitle)\n\ngetTitle x = inner x\n\ninner r = r.title\n",
            ),
            (
                "Page.elm",
                "module Page exposing (f)\n\nimport Types exposing (User)\nimport Helper\n\nf : User -> String\nf u = Helper.getTitle u\n",
            ),
        ]);
        let renamed_a = proj_a.rename("Types.elm", "title", "heading").unwrap();
        let helper_src = renamed_a
            .iter()
            .find(|(p, _)| p.ends_with("Helper.elm"))
            .expect("Helper.elm must be updated");
        assert!(helper_src.1.contains("inner r = r.heading"), "{}", helper_src.1);

        // Trigger B: dependency exposes `secret : Secret` where `Secret` is a private closed alias
        let proj_b = Project::new(&[
            (
                "A.elm",
                "module A exposing (A)\n\ntype alias A = { title : () }\n",
            ),
            (
                "C.elm",
                "module C exposing (secret)\n\ntype alias Secret = { title : () }\n\nsecret : Secret\nsecret = { title = () }\n",
            ),
            (
                "B.elm",
                "module B exposing (f)\n\nimport A exposing (A)\nimport C\n\nf : A\nf = C.secret\n",
            ),
        ]);
        assert!(
            proj_b.rename("A.elm", "title", "heading").is_err(),
            "rename must refuse when unified with a private closed-record alias in a dependency"
        );

        // Trigger C: dependency has private open-record alias `HasTitle` and private `inner`
        // (unifying two named owners `Types.User` and `Helper.HasTitle` must refuse rather than
        // silently editing `Types.User` alone and breaking `Page.elm`).
        let proj_c = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (User)\n\ntype alias User = { title : String, id : Int }\n",
            ),
            (
                "Helper.elm",
                "module Helper exposing (getTitle)\n\ntype alias HasTitle a = { a | title : String }\n\ngetTitle : HasTitle a -> String\ngetTitle = inner\n\ninner r = r.title\n",
            ),
            (
                "Page.elm",
                "module Page exposing (f)\n\nimport Types exposing (User)\nimport Helper\n\nf : User -> String\nf u = Helper.getTitle u\n",
            ),
        ]);
        let err_c = proj_c
            .rename("Types.elm", "title", "heading")
            .expect_err("unifying Types.User with private Helper.HasTitle must refuse");
        assert!(err_c.contains("Helper.HasTitle"), "{err_c}");
    }

    #[test]
    fn scoped_inference_catches_nested_same_shape_closed_records() {
        let proj = Project::new(&[
            (
                "A.elm",
                "module A exposing (WrapperA, makeA)\n\ntype alias WrapperA = { inner : { title : String, id : Int } }\n\nmakeA : WrapperA\nmakeA = { inner = { title = \"a\", id = 1 } }\n",
            ),
            (
                "B.elm",
                "module B exposing (WrapperB, useB)\n\ntype alias WrapperB = { inner : { title : String, id : Int } }\n\nuseB : WrapperB -> String\nuseB w = w.inner.title\n",
            ),
            (
                "Bridge.elm",
                "module Bridge exposing (run)\n\nimport A\nimport B\n\nrun = B.useB A.makeA\n",
            ),
        ]);
        assert!(
            proj.rename("A.elm", "title", "heading").is_err(),
            "rename must refuse when nested same-shape closed records unify through a fieldless bridge"
        );
        assert!(
            proj.removal("A.elm", "title").is_err(),
            "removal must refuse when nested same-shape closed records unify through a fieldless bridge"
        );
    }

    #[test]
    fn scoped_inference_catches_custom_types_with_open_records() {
        // Unifying `Types.User` with `Box.Box`'s open-record variant must refuse
        // (two named owners) rather than silently editing `Types.User` and breaking `Page.elm`.
        let proj = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (User)\n\ntype alias User = { title : String, id : Int }\n",
            ),
            (
                "Box.elm",
                "module Box exposing (Box(..))\n\ntype Box a = MkBox { a | title : String }\n",
            ),
            (
                "Page.elm",
                "module Page exposing (wrap)\n\nimport Types exposing (User)\nimport Box exposing (Box(..))\n\nwrap : User -> Box { id : Int }\nwrap u = MkBox u\n",
            ),
        ]);
        let err = proj
            .rename("Types.elm", "title", "heading")
            .expect_err("unifying Types.User with Box.Box must refuse");
        assert!(err.contains("Box.Box"), "{err}");

        // Unexposed variant constructor wrapped by an unannotated exported helper
        let proj_private_ctor = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (User)\n\ntype alias User = { title : String, id : Int }\n",
            ),
            (
                "Box.elm",
                "module Box exposing (Box, make, unwrap)\n\ntype Box a = MkBox { a | title : String }\n\nmake r = MkBox r\n\nunwrap : Box a -> String\nunwrap (MkBox r) = r.title\n",
            ),
            (
                "Page.elm",
                "module Page exposing (read)\n\nimport Types exposing (User)\nimport Box\n\nread : User -> String\nread u = Box.unwrap (Box.make u)\n",
            ),
        ]);
        let err2 = proj_private_ctor
            .rename("Types.elm", "title", "heading")
            .expect_err("unifying Types.User with Box.Box via unannotated helper must refuse");
        assert!(err2.contains("Box.Box"), "{err2}");
    }

    #[test]
    fn scoped_inference_catches_infix_operator_aliases_and_col0_exposing() {
        // Infix operator exposed even when its backing function is private, both spaced and unspaced.
        for call in ["u </> s", "u</>s"] {
            let proj = Project::new(&[
                (
                    "Types.elm",
                    "module Types\n    exposing (User)\n\ntype alias User = { title : String, id : Int }\n",
                ),
                (
                    "Ops.elm",
                    "module Ops exposing ((</>))\n\ninfix left 5 (</>) = getTitle\n\ngetTitle : { a | title : String } -> String -> String\ngetTitle r s = r.title ++ s\n",
                ),
                (
                    "Page.elm",
                    &format!(
                        "module Page exposing (f)\n\nimport Types\n    exposing (User)\nimport Ops exposing ((</>))\n\nf : User -> String -> String\nf u s = {call}\n"
                    ),
                ),
            ]);
            let renamed = proj.rename("Types.elm", "title", "heading").unwrap();
            let ops_src = renamed
                .iter()
                .find(|(p, _)| p.ends_with("Ops.elm"))
                .unwrap_or_else(|| panic!("Ops.elm must be updated for `{call}`, got: {renamed:?}"));
            assert!(
                ops_src
                    .1
                    .contains("getTitle : { a | heading : String } -> String -> String"),
                "{}",
                ops_src.1
            );
            assert!(
                ops_src.1.contains("getTitle r s = r.heading ++ s"),
                "{}",
                ops_src.1
            );
        }

        // Column-0 `exposing` clause in `module` header does not produce a bogus
        // `"exposing"` declaration or cause a false refusal when it mentions the field.
        let col0 = Project::new(&[
            (
                "Types.elm",
                "module Types\nexposing (User, title)\n\ntype alias User = { title : String, id : Int }\n\ntitle : User -> String\ntitle u = u.title\n",
            ),
        ]);
        let renamed_col0 = col0.rename("Types.elm", "title : String", "heading").unwrap();
        assert!(
            renamed_col0[0].1.contains("type alias User = { heading : String, id : Int }"),
            "{}",
            renamed_col0[0].1
        );
        assert!(
            renamed_col0[0].1.contains("title u = u.heading"),
            "{}",
            renamed_col0[0].1
        );
    }

    #[test]
    fn scoped_inference_catches_same_module_same_shape_records_without_wrapper_noise() {
        // Two same-shape aliases in the same module unified inside that module
        let same_mod = Project::new(&[(
            "Types.elm",
            "module Types exposing (User, Post, convert)\n\ntype alias User = { title : String }\n\ntype alias Post = { title : String }\n\nconvert : User -> Post\nconvert u = u\n",
        )]);
        let err = same_mod
            .rename("Types.elm", "title : String", "heading")
            .expect_err("same-module User -> Post conversion must refuse");
        assert!(err.contains("Types.Post"), "{err}");

        // Two same-shape aliases in the same module unified inside an importer
        let in_importer = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (User, Post)\n\ntype alias User = { title : String }\n\ntype alias Post = { title : String }\n",
            ),
            (
                "Page.elm",
                "module Page exposing (convert)\n\nimport Types exposing (User, Post)\n\nconvert : User -> Post\nconvert u = u\n",
            ),
        ]);
        let err2 = in_importer
            .rename("Types.elm", "title : String", "heading")
            .expect_err("importer User -> Post conversion must refuse");
        assert!(err2.contains("Types.Post"), "{err2}");

        // Two distinct closed records of the same shape inside one alias, unified without spelling `title`
        let pair_mod = Project::new(&[(
            "Types.elm",
            "module Types exposing (Pair, same)\n\ntype alias Pair = { left : { title : String }, right : { title : String } }\n\nsame : Pair -> Bool\nsame p = p.left == p.right\n",
        )]);
        let renamed_pair = pair_mod
            .rename("Types.elm", "title : String", "heading")
            .expect("both slots belong to Types.Pair and must rename together");
        let src = &renamed_pair[0].1;
        assert!(
            src.contains("left : { heading : String }, right : { heading : String }"),
            "{src}"
        );

        // Wrapper aliases referencing one shared record (`Types.Card`) must not
        // inflate `closed_shapes` and trigger spurious full-module value scans.
        let mut files = vec![(
            "Types.elm".to_string(),
            "module Types exposing (Card)\n\ntype alias Card = { title : String, body : String }\n"
                .to_string(),
        )];
        for i in 0..8 {
            files.push((
                format!("Page{i}.elm"),
                format!(
                    "module Page{i} exposing (Model, dummy)\n\nimport Types exposing (Card)\n\ntype alias Model = {{ card : Card, count : Int }}\n\ndummy : Int -> Int\ndummy x = x + 1\n"
                ),
            ));
        }
        let wrap_proj = project_of(files);
        let (_, counts) = references_counting_work(&wrap_proj, "Types.elm", "title");
        let work = counts.get("module step").copied().unwrap_or_default();
        assert_eq!(
            work, 8,
            "wrapper aliases sharing one slot must not trigger Step 5 ShapeReach walks"
        );
    }

    #[test]
    fn scoped_inference_keeps_anonymous_record_helper_watched_after_early_unification() {
        let proj = Project::new(&[
            (
                "Dep.elm",
                "module Dep exposing (bridge)\n\nbridge : { title : String } -> String\nbridge r = r.title\n",
            ),
            (
                "A.elm",
                "module A exposing (..)\n\nimport Dep\n\ntype alias User = { title : String }\n\nuseUser : User -> String\nuseUser u =\n    let\n        _ = u.title\n    in\n    Dep.bridge u\n",
            ),
            (
                "C.elm",
                "module C exposing (..)\n\nimport Dep\n\ntype alias Post = { title : String }\n\nusePost : Post -> String\nusePost p = Dep.bridge p\n",
            ),
        ]);
        for marker in ["title : String", "title\n"] {
            let err = proj
                .rename("A.elm", marker, "heading")
                .expect_err("anonymous helper unified with A.User must stay watched and catch C.Post");
            assert!(err.contains("C.Post"), "{marker}: {err}");
        }
    }

    #[test]
    fn scoped_inference_flattens_composed_extensible_record_aliases() {
        // Derived = WithId { title : String } (outer row has `id`, inner closed record has `title`)
        let proj1 = Project::new(&[
            (
                "Base.elm",
                "module Base exposing (WithId)\n\ntype alias WithId a = { a | id : Int }\n",
            ),
            (
                "A.elm",
                "module A exposing (Derived, read)\n\nimport Base exposing (WithId)\n\ntype alias Derived = WithId { title : String }\n\nread : Derived -> String\nread d = d.title\n",
            ),
            (
                "B.elm",
                "module B exposing (User)\n\ntype alias User = { id : Int, title : String }\n",
            ),
            (
                "C.elm",
                "module C exposing (go)\n\nimport A\nimport B exposing (User)\n\ngo : User -> String\ngo u = A.read u\n",
            ),
        ]);
        let err1 = proj1
            .rename("B.elm", "title : String", "heading")
            .expect_err("flattened shape [id, title] of Derived must match User and refuse");
        assert!(err1.contains("A.Derived"), "{err1}");

        // Derived = WithTitle { id : Int } (outer row has `title`, inner closed record has `id`)
        let proj2 = Project::new(&[
            (
                "Base.elm",
                "module Base exposing (WithTitle)\n\ntype alias WithTitle a = { a | title : String }\n",
            ),
            (
                "A.elm",
                "module A exposing (Derived, read)\n\nimport Base exposing (WithTitle)\n\ntype alias Derived = WithTitle { id : Int }\n\nread : Derived -> String\nread d = d.title\n",
            ),
            (
                "B.elm",
                "module B exposing (User)\n\ntype alias User = { id : Int, title : String }\n",
            ),
            (
                "C.elm",
                "module C exposing (go)\n\nimport A\nimport B exposing (User)\n\ngo : User -> String\ngo u = A.read u\n",
            ),
        ]);
        let err2 = proj2
            .rename("B.elm", "title : String", "heading")
            .expect_err("flattened shape [id, title] of WithTitle { id : Int } must refuse");
        assert!(err2.contains("Base.WithTitle"), "{err2}");
    }

    #[test]
    fn scoped_inference_propagates_package_aliases_into_scanned_deps() {
        // `Dep` is in `scanned_deps` and wraps `Browser.Document` without spelling `title`;
        // `App` imports `Dep` and `Types` without importing `Browser` or spelling `Document` or `title`.
        let proj = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (Page)\n\ntype alias Page = { title : String, body : List Int }\n",
            ),
            (
                "Dep.elm",
                "module Dep exposing (asDoc)\n\nimport Browser\n\nasDoc : Browser.Document Int -> Browser.Document Int\nasDoc d = d\n",
            ),
            (
                "App.elm",
                "module App exposing (show)\n\nimport Dep\nimport Types exposing (Page)\n\nshow : Page -> Page\nshow p = Dep.asDoc p\n",
            ),
        ]);
        let err = proj
            .rename("Types.elm", "title : String", "heading")
            .expect_err("package alias Browser.Document bridged via scanned_deps must refuse");
        assert!(err.contains("Browser.Internal.Page"), "{err}");
    }

    #[test]
    fn scoped_inference_handles_multiple_project_wrappers_of_package_record() {
        // Two wrappers of `Browser.Document` (`Wa`/`Wb` and `Zz`/`Wb`): alphabetical order
        // of an unrelated decoy wrapper must not affect refusal on the bridging wrapper.
        for decoy in ["Wa", "Zz"] {
            let proj = Project::new(&[
                (
                    "Types.elm",
                    "module Types exposing (Page)\n\ntype alias Page = { title : String, body : List Int }\n",
                ),
                (
                    &format!("{decoy}.elm"),
                    &format!(
                        "module {decoy} exposing (Layout)\n\nimport Browser\n\ntype alias Layout = {{ doc : Browser.Document Int }}\n"
                    ),
                ),
                (
                    "Wb.elm",
                    "module Wb exposing (View)\n\nimport Browser\n\ntype alias View = { page : Browser.Document Int }\n",
                ),
                (
                    "Y.elm",
                    &format!(
                        "module Y exposing (useY)\n\nimport Types exposing (Page)\nimport {decoy}\n\nuseY : Page -> String\nuseY p = p.title\n"
                    ),
                ),
                (
                    "X.elm",
                    "module X exposing (x)\n\nimport Types\nimport Wb\n\nx : Types.Page -> Wb.View\nx p = { page = p }\n",
                ),
            ]);
            let err = proj
                .rename("Types.elm", "title : String", "heading")
                .expect_err("multi-wrapper package record bridge must refuse regardless of module order");
            assert!(err.contains("Browser.Internal.Page"), "{decoy}: {err}");
        }

        // Two scanned_deps modules (`Dep1`, `Dep2`) wrapping `Browser.Document` in a `type alias`,
        // where `App2` only imports `Types` and `Dep2` and calls a helper `Dep2.asDoc2`.
        let alias_helper = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (Page)\n\ntype alias Page = { title : String, body : List Int }\n",
            ),
            (
                "Dep1.elm",
                "module Dep1 exposing (Doc1)\n\nimport Browser\n\ntype alias Doc1 = Browser.Document Int\n",
            ),
            (
                "App1.elm",
                "module App1 exposing (use1)\n\nimport Dep1\nimport Types exposing (Page)\n\nuse1 : Page -> String\nuse1 p = p.title\n",
            ),
            (
                "Dep2.elm",
                "module Dep2 exposing (Doc2, asDoc2)\n\nimport Browser\n\ntype alias Doc2 = Browser.Document Int\n\nasDoc2 : Doc2 -> Doc2\nasDoc2 d = d\n",
            ),
            (
                "App2.elm",
                "module App2 exposing (show)\n\nimport Dep2\nimport Types exposing (Page)\n\nshow : Page -> Page\nshow p = Dep2.asDoc2 p\n",
            ),
        ]);
        let err_alias = alias_helper
            .rename("Types.elm", "title : String", "heading")
            .expect_err("Dep2 alias wrapper + helper must refuse with Browser.Internal.Page");
        assert!(err_alias.contains("Browser.Internal.Page"), "{err_alias}");

        // Same setup with a custom `type` wrapping `Browser.Document` in `Dep2`.
        let union_wrapper = Project::new(&[
            (
                "Types.elm",
                "module Types exposing (Page)\n\ntype alias Page = { title : String, body : List Int }\n",
            ),
            (
                "Dep1.elm",
                "module Dep1 exposing (Doc1)\n\nimport Browser\n\ntype alias Doc1 = Browser.Document Int\n",
            ),
            (
                "App1.elm",
                "module App1 exposing (use1)\n\nimport Dep1\nimport Types exposing (Page)\n\nuse1 : Page -> String\nuse1 p = p.title\n",
            ),
            (
                "Dep2.elm",
                "module Dep2 exposing (Custom2(..))\n\nimport Browser\n\ntype Custom2 = MkDoc2 (Browser.Document Int)\n",
            ),
            (
                "App2.elm",
                "module App2 exposing (wrap)\n\nimport Dep2 exposing (Custom2(..))\nimport Types exposing (Page)\n\nwrap : Page -> Custom2\nwrap p = MkDoc2 p\n",
            ),
        ]);
        let err_union = union_wrapper
            .rename("Types.elm", "title : String", "heading")
            .expect_err("Dep2 custom type wrapping Browser.Document must refuse");
        assert!(err_union.contains("Browser.Internal.Page"), "{err_union}");
    }

    #[test]
    fn shape_reach_dedups_multi_seed_slot_and_unions_importers() {
        // Modules: 0=Types, 1=Wa, 2=Wb, 3=Y (imports Types, Wa), 4=X (imports Types, Wb),
        // 5=Z (imports Wa, Wb only).
        let importers = vec![
            vec![3, 4], // Types -> Y, X
            vec![3, 5], // Wa -> Y, Z
            vec![4, 5], // Wb -> X, Z
            vec![],     // Y
            vec![],     // X
            vec![],     // Z
        ];
        let mut reach = ShapeReach::default();
        // Multi-seed single slot 10 (`Wa` and `Wb`): Z is reached via both seeds of slot 10,
        // so it must only count once and stay out of `by_two`.
        let mut declaring = vec![(1, 10), (2, 10)];
        reach.count(&declaring, &importers);
        assert!(
            reach.by_two.is_empty(),
            "same slot from two seeds must not double-count common importer Z: {:?}",
            reach.by_two
        );
        // Adding a second distinct slot 20 at `Types` reaches Y (via Wa+Types) and X (via Wb+Types),
        // while Z still only has slot 10.
        declaring.push((0, 20));
        reach.count(&declaring, &importers);
        let mut got = reach.by_two.clone();
        got.sort();
        assert_eq!(got, vec![3, 4], "expected Y and X in by_two, not Z");
    }
}
