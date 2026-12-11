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
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use tower_lsp::lsp_types::{Range, Url};
use tree_sitter::{Node, Tree};

use crate::parser::{child_of_kind, range_of};

type Name = Rc<str>;

/// A module of the project as the index holds it
pub struct SourceModule<'t> {
    pub uri: &'t str,
    pub source: &'t str,
    pub tree: &'t Tree,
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

/// Cached source text, syntax trees, and module path listings of Elm package modules across calls
#[derive(Default)]
pub struct PackageCache {
    files: Mutex<HashMap<PathBuf, Arc<(String, Tree)>>>,
    dir_index: Mutex<HashMap<PathBuf, Vec<(String, PathBuf)>>>,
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
    uri: &str,
    at: tree_sitter::Point,
    new_name: &str,
) -> Option<Result<Vec<FieldEdit>, String>> {
    infer_field(
        modules,
        package_dirs,
        cache,
        uri,
        at,
        RunMode::FieldClass,
        |inference, node| inference.plan_rename(uri, node, new_name),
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
    uri: &str,
    at: tree_sitter::Point,
) -> Option<Result<Vec<FieldEdit>, String>> {
    infer_field(
        modules,
        package_dirs,
        cache,
        uri,
        at,
        RunMode::FieldClass,
        |inference, node| inference.plan_references(uri, node),
    )
}

/// The field in the record type that declares the field at `at` in the module
/// `uri`. `None` where no field stands there, and where the server cannot
/// tell the record or no module of the project declares it.
pub fn field_definition(
    modules: &[SourceModule],
    package_dirs: &[PathBuf],
    cache: Option<&PackageCache>,
    uri: &str,
    at: tree_sitter::Point,
) -> Option<FieldEdit> {
    infer_field(
        modules,
        package_dirs,
        cache,
        uri,
        at,
        RunMode::Definition,
        |inference, node| inference.declaration_of(uri, node),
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
    uri: &str,
    at: tree_sitter::Point,
) -> Option<Result<FieldRemoval, String>> {
    infer_field(
        modules,
        package_dirs,
        cache,
        uri,
        at,
        RunMode::Removal,
        |inference, node| inference.plan_removal(uri, node),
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
/// inference with the id of the field's node to `plan`
fn infer_field<T: Send>(
    modules: &[SourceModule],
    package_dirs: &[PathBuf],
    cache: Option<&PackageCache>,
    uri: &str,
    at: tree_sitter::Point,
    mode: RunMode,
    plan: impl FnOnce(&mut Inference, usize) -> Result<T, String> + Send,
) -> Option<Result<T, String>> {
    let module = modules.iter().find(|m| m.uri == uri)?;
    let node = module.tree.root_node().descendant_for_point_range(at, at)?;
    let field = field_name_at(node, module.source)?.to_string();
    let node_id = node.id();
    let node_byte = node.start_byte();
    // Deep expressions and types recurse deeply, so the work gets a stack of its own
    let result = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn_scoped(scope, || {
                let packages = PackageModules::read(package_dirs, modules, cache);
                let mut inference = Inference::new(modules, &packages, &field);
                inference.run_scoped(uri, node_id, node_byte, mode);
                plan(&mut inference, node_id)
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

struct Value<'t> {
    declaration: Option<Node<'t>>,
    annotation: Option<Node<'t>>,
}

struct ModuleBody<'t> {
    aliases: HashMap<Name, Node<'t>>,
    unions: HashMap<Name, Node<'t>>,
    /// Each variant with the name of its type
    variants: HashMap<Name, Name>,
    values: HashMap<Name, Value<'t>>,
    operators: HashMap<Name, Operator>,
}

struct Module<'t> {
    name: Name,
    /// The uri of a module of the project, `None` for one of a package
    uri: Option<&'t str>,
    /// The package of a package module, by its place in the list of packages
    package: Option<usize>,
    source: &'t str,
    root: Node<'t>,
    exposing: Exposing,
    imports: Vec<Import>,
    /// Lazily populated on first declaration lookup so untouched modules pay zero index cost
    body: OnceCell<ModuleBody<'t>>,
}

pub(crate) fn text<'s>(node: Node, source: &'s str) -> &'s str {
    &source[node.byte_range()]
}

fn is_comment(node: Node) -> bool {
    matches!(node.kind(), "line_comment" | "block_comment")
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

impl<'t> Module<'t> {
    /// Read only the module header and its imports; declarations are parsed lazily via `body()`.
    fn read(
        uri: Option<&'t str>,
        package: Option<usize>,
        source: &'t str,
        root: Node<'t>,
    ) -> Option<Self> {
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
        let name = text(declaration.child_by_field_name("name")?, source);
        let exposing = declaration
            .child_by_field_name("exposing")
            .map(|list| read_exposing(list, source))
            .unwrap_or(Exposing::Some(Exposed::default()));
        // The imports every module has come before its own, which a later import of a type of the same name overrides
        let mut imports = default_imports();
        imports.extend(own_imports);
        Some(Module {
            name: name.into(),
            uri,
            package,
            source,
            root,
            exposing,
            imports,
            body: OnceCell::new(),
        })
    }

    fn body(&self) -> &ModuleBody<'t> {
        self.body.get_or_init(|| {
            let source = self.source;
            let mut aliases = HashMap::new();
            let mut unions = HashMap::new();
            let mut variants = HashMap::new();
            let mut values = HashMap::new();
            let mut operators = HashMap::new();
            let mut annotations: HashMap<Name, Node<'t>> = HashMap::new();
            let mut cursor = self.root.walk();
            for child in self.root.named_children(&mut cursor) {
                match child.kind() {
                    "type_alias_declaration" => {
                        if let Some(name) = child.child_by_field_name("name") {
                            aliases.insert(text(name, source).into(), child);
                        }
                    }
                    "type_declaration" => {
                        if let Some(name) = child.child_by_field_name("name") {
                            let type_name: Name = text(name, source).into();
                            for variant in field_children(child, "unionVariant") {
                                if let Some(variant_name) = variant.child_by_field_name("name") {
                                    variants
                                        .insert(text(variant_name, source).into(), type_name.clone());
                                }
                            }
                            unions.insert(type_name, child);
                        }
                    }
                    "type_annotation" | "port_annotation" => {
                        if let (Some(name), Some(ty)) = (
                            child.child_by_field_name("name"),
                            child.child_by_field_name("typeExpression"),
                        ) {
                            annotations.insert(text(name, source).into(), ty);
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
                        }
                    }
                    "value_declaration" => {
                        if let Some(name) = declared_name(child, source) {
                            values.insert(
                                name.into(),
                                Value {
                                    declaration: Some(child),
                                    annotation: None,
                                },
                            );
                        }
                    }
                    _ => {}
                }
            }
            for (name, annotation) in annotations {
                values
                    .entry(name)
                    .or_insert(Value {
                        declaration: None,
                        annotation: None,
                    })
                    .annotation = Some(annotation);
            }
            ModuleBody {
                aliases,
                unions,
                variants,
                values,
                operators,
            }
        })
    }

    /// Whether the module declares an alias of a closed record by this name.
    /// Only such an alias is also a constructor, so the value of the name of
    /// another alias is whatever else the module sees by it.
    fn is_record_alias(&self, name: &str) -> bool {
        self.body()
            .aliases
            .get(name)
            .and_then(|declaration| declaration.child_by_field_name("typeExpression"))
            .and_then(record_type_of)
            .is_some_and(|record| record.child_by_field_name("baseRecord").is_none())
    }

    fn exports_value(&self, name: &str) -> bool {
        self.body().values.contains_key(name)
            && match &self.exposing {
                Exposing::All => true,
                Exposing::Some(exposed) => exposed.values.contains(name),
            }
    }

    fn exports_type(&self, name: &str) -> bool {
        let body = self.body();
        (body.aliases.contains_key(name) || body.unions.contains_key(name))
            && match &self.exposing {
                Exposing::All => true,
                Exposing::Some(exposed) => exposed.types.contains_key(name),
            }
    }

    fn exports_operator(&self, op: &str) -> bool {
        self.body().operators.contains_key(op)
            && match &self.exposing {
                Exposing::All => true,
                Exposing::Some(exposed) => exposed.operators.contains(op),
            }
    }

    fn exports_variant(&self, name: &str) -> bool {
        self.body()
            .variants
            .get(name)
            .is_some_and(|ty| match &self.exposing {
                Exposing::All => true,
                Exposing::Some(exposed) => exposed.types.get(ty) == Some(&true),
            })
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
// Packages

/// The modules of the packages that the project's imports reach, read from
/// their sources
struct PackageModules {
    modules: Vec<PackageModule>,
}

struct PackageModule {
    package: usize,
    parsed: Arc<(String, Tree)>,
}

impl PackageModule {
    fn source(&self) -> &str {
        &self.parsed.0
    }

    fn tree(&self) -> &Tree {
        &self.parsed.1
    }
}

fn imported_modules(root: Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        match child.kind() {
            "line_comment" | "block_comment" | "module_declaration" => continue,
            "import_clause" => {
                if let Some(name) = child.child_by_field_name("moduleName") {
                    out.push(text(name, source).to_string());
                }
            }
            _ => break,
        }
    }
    out
}

impl PackageModules {
    fn read(dirs: &[PathBuf], project: &[SourceModule], cache: Option<&PackageCache>) -> Self {
        let mut modules = Vec::new();
        let mut parser: Option<tree_sitter::Parser> = None;
        // Where each module of each package lies (cached per package dir across calls)
        let mut paths: HashMap<String, Vec<(usize, PathBuf)>> = HashMap::new();
        for (package, dir) in dirs.iter().enumerate() {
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
                paths.entry(name).or_default().push((package, path));
            }
        }
        // A module of a package that imports a name looks in its own package first
        let mut wanted: Vec<(Option<usize>, String)> = default_imports()
            .iter()
            .map(|import| (None, import.module.to_string()))
            .chain(
                project
                    .iter()
                    .flat_map(|m| imported_modules(m.tree.root_node(), m.source))
                    .map(|m| (None, m)),
            )
            .collect();
        wanted.reverse();
        let mut read: HashSet<(usize, String)> = HashSet::new();
        while let Some((from, name)) = wanted.pop() {
            let Some(candidates) = paths.get(&name) else {
                continue;
            };
            let Some((package, path)) = candidates
                .iter()
                .find(|(p, _)| Some(*p) == from)
                .or_else(|| candidates.first())
            else {
                continue;
            };
            if !read.insert((*package, name)) {
                continue;
            }
            let cached = cache.and_then(|c| c.files.lock().ok()?.get(path).cloned());
            let parsed = match cached {
                Some(entry) => entry,
                None => {
                    let Ok(source) = std::fs::read_to_string(path) else {
                        continue;
                    };
                    let p = parser.get_or_insert_with(|| {
                        let mut p = tree_sitter::Parser::new();
                        let _ = p.set_language(&tree_sitter_elm::LANGUAGE.into());
                        p
                    });
                    let Some(tree) = p.parse(&source, None) else {
                        continue;
                    };
                    let entry = Arc::new((source, tree));
                    if let Some(c) = cache {
                        if let Ok(mut guard) = c.files.lock() {
                            guard.insert(path.clone(), Arc::clone(&entry));
                        }
                    }
                    entry
                }
            };
            for imported in imported_modules(parsed.1.root_node(), &parsed.0) {
                wanted.push((Some(*package), imported));
            }
            modules.push(PackageModule {
                package: *package,
                parsed,
            });
        }
        PackageModules { modules }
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

struct Occurrence<'t> {
    module: usize,
    node: Node<'t>,
    owner: Owner,
    slot: u32,
    /// The declaration that the use stands in, for the uncertainty it carries
    declaration: Option<usize>,
    /// The record type, expression or pattern that holds the field
    container: Node<'t>,
    /// The uses of the variable that a record pattern binds
    bound: Vec<Node<'t>>,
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
            map: HashMap::new(),
            new_vars,
            tainted: false,
        }
    }
}

const GENERIC: u32 = u32::MAX;

/// An expression or a pattern in a module, where the inference is or was
type Place<'t> = (usize, Node<'t>);

/// Mutable worklist state for demand-driven scoped inference.
#[derive(Default)]
struct ScopeState {
    watched_values: HashSet<(usize, Name)>,
    pending_watched_values: Vec<(usize, Name)>,
    watched_types: HashSet<(usize, Name)>,
    pending_watched_types: Vec<(usize, Name)>,
    /// Closed record shapes (sorted field names) -> modules declaring them
    closed_shapes: HashMap<Vec<Name>, Vec<usize>>,
    /// `(module, owner_name)` -> closed record shapes containing `self.field`
    owner_shapes: HashMap<(usize, Name), Vec<Vec<Name>>>,
}

/// What a top level declaration that another one asks for puts aside
struct TopLevel<'t> {
    level: u32,
    scopes: Vec<HashMap<Name, Local>>,
    type_scopes: Vec<HashMap<Name, Ty>>,
    current: Option<Place<'t>>,
}

struct Inference<'t> {
    modules: Vec<Module<'t>>,
    /// The modules of each name. Packages can each have an internal module of the same name.
    by_name: HashMap<Name, Vec<usize>>,
    field: Name,
    vars: Vec<VarCell>,
    /// Lowest variable index mutated by `bind` during the current top-level check,
    /// used to reclaim temporary local inference variables once a function body finishes.
    min_bound_var: u32,
    slots: Vec<u32>,
    /// True when the equivalence class rooted at `slot` includes a named `Alias` or `Union` owner.
    slot_is_named: Vec<bool>,
    /// Ground `Rc<RecordTy>` / `Ty` pointers already known not to require caller watching.
    not_watchable: HashSet<usize>,
    /// Cached `contains_ident(source, self.field)` per module.
    module_has_field: Vec<Option<bool>>,
    level: u32,
    aliases: HashMap<(usize, Name), Option<Rc<Template>>>,
    unions: HashMap<(usize, Name), Option<Rc<UnionTemplate>>>,
    values: HashMap<(usize, Name), ValueState>,
    checked: HashSet<(usize, Name)>,
    scopes: Vec<HashMap<Name, Local>>,
    /// Type variables of the annotations around, which annotations of let bindings share
    type_scopes: Vec<HashMap<Name, Ty>>,
    /// For each declaration, the first expression or pattern that the inference could not type
    tainted: Vec<Option<Place<'t>>>,
    declaration_stack: Vec<usize>,
    /// The expression or pattern that the inference is at
    current: Option<Place<'t>>,
    occurrences: Vec<Occurrence<'t>>,
    /// Slots of the field in records that packages declare, with the record's name
    package_slots: Vec<(u32, String)>,
    /// Package aliases whose expansion touched a package slot of `self.field` (e.g. `Browser.Document`)
    package_field_aliases: Vec<Name>,
    /// Each join of two slots of the field asked about, with where the inference was,
    /// to tell how two records came to share it
    joins: Vec<(u32, u32, Option<Place<'t>>)>,
    /// Each call of the constructor of a record alias in the project, by the
    /// alias's module and name. Its arguments follow the fields in order.
    constructor_calls: Vec<((usize, Name), Place<'t>)>,
}

impl<'t> Inference<'t> {
    fn new(project: &[SourceModule<'t>], packages: &'t PackageModules, field: &str) -> Self {
        let mut modules = Vec::new();
        for package in &packages.modules {
            if let Some(module) = Module::read(
                None,
                Some(package.package),
                package.source(),
                package.tree().root_node(),
            ) {
                modules.push(module);
            }
        }
        for module in project {
            if let Some(module) = Module::read(
                Some(module.uri),
                None,
                module.source,
                module.tree.root_node(),
            ) {
                modules.push(module);
            }
        }
        let mut by_name: HashMap<Name, Vec<usize>> = HashMap::new();
        for (index, module) in modules.iter().enumerate() {
            by_name.entry(module.name.clone()).or_default().push(index);
        }
        let module_count = modules.len();
        Inference {
            modules,
            by_name,
            field: field.into(),
            vars: Vec::new(),
            min_bound_var: u32::MAX,
            slots: Vec::new(),
            slot_is_named: Vec::new(),
            not_watchable: HashSet::new(),
            module_has_field: vec![None; module_count],
            level: 0,
            aliases: HashMap::new(),
            unions: HashMap::new(),
            values: HashMap::new(),
            checked: HashSet::new(),
            scopes: Vec::new(),
            type_scopes: Vec::new(),
            tainted: Vec::new(),
            declaration_stack: Vec::new(),
            current: None,
            occurrences: Vec::new(),
            package_slots: Vec::new(),
            package_field_aliases: Vec::new(),
            joins: Vec::new(),
            constructor_calls: Vec::new(),
        }
    }

    fn has_field(&mut self, m: usize) -> bool {
        if let Some(cached) = self.module_has_field[m] {
            return cached;
        }
        let found = contains_ident(self.modules[m].source, &self.field);
        self.module_has_field[m] = Some(found);
        found
    }

    /// Check the single top-level declaration in `m` that spans `byte_offset`.
    fn check_enclosing_declaration(&mut self, m: usize, byte_offset: usize) {
        let root = self.modules[m].root;
        let source = self.modules[m].source;
        let mut cursor = root.walk();
        for child in root.named_children(&mut cursor) {
            if child.start_byte() <= byte_offset && byte_offset <= child.end_byte() {
                let name = child.child_by_field_name("name").map(|n| text(n, source));
                match (child.kind(), name) {
                    ("type_alias_declaration", Some(name)) => {
                        self.alias_template(m, name);
                    }
                    ("type_declaration", Some(name)) => {
                        self.union_template(m, name);
                    }
                    ("type_annotation" | "port_annotation", Some(name)) => {
                        self.value_scheme(m, name);
                        self.check_value(m, name);
                    }
                    ("value_declaration", _) => {
                        if let Some(name) = declared_name(child, source) {
                            self.check_value(m, name);
                        }
                    }
                    _ => {}
                }
                break;
            }
        }
    }

    /// Infer only the modules and declarations reachable from the target field/type,
    /// expanding via a fixed-point worklist whenever extensible/anonymous records or
    /// structural unification bridge into additional modules.
    fn run_scoped(&mut self, uri: &str, node_id: usize, node_byte: usize, mode: RunMode) {
        let Some(start_m) = self.modules.iter().position(|m| m.uri == Some(uri)) else {
            return;
        };

        // Step 0: Check only the declaration surrounding the cursor.
        self.check_enclosing_declaration(start_m, node_byte);
        if mode == RunMode::Definition && self.declaration_of(uri, node_id).is_ok() {
            return;
        }

        // Build lightweight project import adjacency lists from the already-parsed headers.
        let n = self.modules.len();
        let mut direct_imports: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut direct_importers: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (m, imports) in direct_imports.iter_mut().enumerate() {
            if !self.is_project(m) {
                continue;
            }
            let import_names: Vec<Name> = self.modules[m]
                .imports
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
            .position(|o| o.module == start_m && o.node.id() == node_id);
        let mut active_modules: HashSet<usize> = HashSet::new();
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

        let mut scanned_deps: HashSet<usize> = HashSet::new();
        let mut state = ScopeState::default();
        let mut watched_pkg_aliases: HashSet<Name> = HashSet::new();
        let mut pending_pkg_aliases: Vec<Name> = Vec::new();
        let mut checked_same_shape: HashSet<usize> = HashSet::new();
        let mut checked_constructors: HashSet<(usize, Name, usize)> = HashSet::new();

        // Watch the enclosing function itself if it already has an open/anonymous slot of `self.field`
        // (for instance, when invoked inside an unannotated helper `f r = r.title`).
        for (key, val_state) in self.values.clone() {
            if let ValueState::Done(scheme) = val_state {
                if self.scheme_needs_watch(&scheme.ty) && state.watched_values.insert(key.clone()) {
                    state.pending_watched_values.push(key);
                }
            }
        }
        for (key, tmpl) in self.aliases.clone() {
            if let Some(tmpl) = tmpl {
                self.record_alias_metadata(key.0, &key.1, &tmpl, &mut state);
            }
        }

        loop {
            let mut progress = false;

            // 1. Check declarations mentioning `self.field` (or already-watched symbols) in newly activated modules.
            if !pending_active.is_empty() {
                progress = true;
                let mut batch = std::mem::take(&mut pending_active);
                batch.sort_by(|a, b| self.modules[*a].name.cmp(&self.modules[*b].name));
                for m in batch {
                    if self.has_field(m) {
                        let field = self.field.clone();
                        self.check_module_decls_matching(m, &field, false, &mut state);
                    }
                    let existing_names: Vec<Name> = state
                        .watched_values
                        .iter()
                        .chain(state.watched_types.iter())
                        .filter(|(def_m, _)| *def_m == m || direct_imports[m].contains(def_m))
                        .map(|(_, name)| name.clone())
                        .chain(watched_pkg_aliases.iter().cloned())
                        .collect();
                    for name in existing_names {
                        if contains_ident(self.modules[m].source, &name) {
                            self.check_module_decls_matching(m, &name, false, &mut state);
                        }
                    }
                }
            }

            // 2. Scan exported field-mentioning signatures in transitive project dependencies of active_modules
            // (catches extensible-record helpers like `Helper.titleOf` defined outside the target's import cone).
            let mut dep_queue: VecDeque<usize> = active_modules.iter().copied().collect();
            let mut visited_for_deps: HashSet<usize> = active_modules.clone();
            let mut new_deps: Vec<usize> = Vec::new();
            while let Some(cur) = dep_queue.pop_front() {
                for &dep in &direct_imports[cur] {
                    if visited_for_deps.insert(dep) {
                        dep_queue.push_back(dep);
                        if !active_modules.contains(&dep) && scanned_deps.insert(dep) {
                            new_deps.push(dep);
                        }
                    }
                }
            }
            if !new_deps.is_empty() {
                new_deps.sort_by(|a, b| self.modules[*a].name.cmp(&self.modules[*b].name));
                for d in new_deps {
                    if self.has_field(d) {
                        progress = true;
                        let field = self.field.clone();
                        self.check_module_decls_matching(d, &field, true, &mut state);
                    }
                }
            }

            // 3. Propagate newly discovered watched types and watched values to their defining module and importers.
            let pending_watched: Vec<(usize, Name)> =
                std::mem::take(&mut state.pending_watched_types)
                    .into_iter()
                    .chain(std::mem::take(&mut state.pending_watched_values))
                    .collect();
            if !pending_watched.is_empty() {
                progress = true;
                for (def_m, sym_name) in pending_watched {
                    for m in std::iter::once(def_m).chain(direct_importers[def_m].iter().copied()) {
                        let exported_only = if active_modules.contains(&m) {
                            false
                        } else if scanned_deps.contains(&m) {
                            true
                        } else {
                            continue;
                        };
                        if contains_ident(self.modules[m].source, &sym_name) {
                            self.check_module_decls_matching(
                                m,
                                &sym_name,
                                exported_only,
                                &mut state,
                            );
                        }
                    }
                }
            }

            // Propagate any package alias mentioning `self.field` (e.g. `Browser.Document`)
            for pkg_alias in std::mem::take(&mut self.package_field_aliases) {
                if watched_pkg_aliases.insert(pkg_alias.clone()) {
                    pending_pkg_aliases.push(pkg_alias);
                }
            }
            if !pending_pkg_aliases.is_empty() {
                progress = true;
                let mut active_sorted: Vec<usize> = active_modules.iter().copied().collect();
                active_sorted.sort_by(|a, b| self.modules[*a].name.cmp(&self.modules[*b].name));
                for pkg_alias in std::mem::take(&mut pending_pkg_aliases) {
                    for &m in &active_sorted {
                        if contains_ident(self.modules[m].source, &pkg_alias) {
                            self.check_module_decls_matching(m, &pkg_alias, false, &mut state);
                        }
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
                        if !contains_ident(self.modules[m].source, &alias_name) {
                            continue;
                        }
                        progress = true;
                        self.check_value_bodies_matching(m, &alias_name);
                    }
                }
            }

            // 5. Same-shape closed records: only for closed record shapes belonging to the
            // target slot's equivalence class, if another module declares the exact same field set,
            // check active modules that can transitively reach both modules.
            let target_shapes: HashSet<Vec<Name>> = if let Some(occ_idx) = target_occ {
                let target_root = self.find(self.occurrences[occ_idx].slot);
                let mut shapes = HashSet::new();
                for i in 0..self.occurrences.len() {
                    if self.find(self.occurrences[i].slot) == target_root {
                        if let Owner::Alias(_, name) | Owner::Union(_, name) =
                            &self.occurrences[i].owner
                        {
                            if let Some(list) = state
                                .owner_shapes
                                .get(&(self.occurrences[i].module, name.clone()))
                            {
                                shapes.extend(list.iter().cloned());
                            }
                        }
                    }
                }
                shapes
            } else {
                HashSet::new()
            };
            let mut candidate_same_shape: HashSet<usize> = HashSet::new();
            for shape in &target_shapes {
                if let Some(mods) = state.closed_shapes.get(shape) {
                    if mods.len() >= 2 {
                        let mut reach_count: HashMap<usize, usize> = HashMap::new();
                        for &decl_m in mods {
                            let mut seen = HashSet::from([decl_m]);
                            let mut q = VecDeque::from([decl_m]);
                            while let Some(c) = q.pop_front() {
                                if active_modules.contains(&c) {
                                    let cnt = reach_count.entry(c).or_insert(0);
                                    *cnt += 1;
                                    if *cnt >= 2 {
                                        candidate_same_shape.insert(c);
                                    }
                                }
                                for &imp in &direct_importers[c] {
                                    if seen.insert(imp) {
                                        q.push_back(imp);
                                    }
                                }
                            }
                        }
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

            if mode == RunMode::Definition && self.declaration_of(uri, node_id).is_ok() {
                return;
            }
            if !progress {
                break;
            }
        }
    }

    /// Check top-level declarations in `m` whose source text contains `needle`.
    /// When `exported_only` is true, only inspects exported signatures/types (for dependency scanning).
    fn check_module_decls_matching(
        &mut self,
        m: usize,
        needle: &str,
        exported_only: bool,
        state: &mut ScopeState,
    ) {
        let root = self.modules[m].root;
        let source = self.modules[m].source;
        let mut cursor = root.walk();
        let children: Vec<Node<'t>> = root
            .named_children(&mut cursor)
            .filter(|c| !is_comment(*c))
            .collect();

        for child in children {
            let chunk = text(child, source);
            if !contains_ident(chunk, needle) {
                continue;
            }
            let name = child.child_by_field_name("name").map(|n| text(n, source));
            match (child.kind(), name) {
                ("type_alias_declaration", Some(name)) => {
                    if exported_only && !self.modules[m].exports_type(name) {
                        continue;
                    }
                    if let Some(tmpl) = self.alias_template(m, name) {
                        self.record_alias_metadata(m, name, &tmpl, state);
                    }
                }
                ("type_declaration", Some(name)) => {
                    if exported_only && !self.modules[m].exports_type(name) {
                        continue;
                    }
                    if let Some(tmpl) = self.union_template(m, name) {
                        for args in tmpl.variants.values() {
                            for arg in args {
                                self.record_closed_record_shapes(m, name, arg, state);
                            }
                        }
                    }
                }
                ("type_annotation" | "port_annotation", Some(name)) => {
                    if exported_only && !self.modules[m].exports_value(name) {
                        continue;
                    }
                    if let Some(scheme) = self.value_scheme(m, name) {
                        if self.scheme_needs_watch(&scheme.ty) {
                            let key = (m, Name::from(name));
                            if state.watched_values.insert(key.clone()) {
                                state.pending_watched_values.push(key);
                            }
                        }
                    }
                    if !exported_only {
                        self.check_value(m, name);
                    }
                }
                ("value_declaration", _) => {
                    if let Some(name) = declared_name(child, source) {
                        if exported_only && !self.modules[m].exports_value(name) {
                            continue;
                        }
                        if !exported_only {
                            self.check_value(m, name);
                        }
                        if let Some(scheme) = self.value_scheme(m, name) {
                            if self.scheme_needs_watch(&scheme.ty) {
                                let key = (m, Name::from(name));
                                if state.watched_values.insert(key.clone()) {
                                    state.pending_watched_values.push(key);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Check only `value_declaration` bodies (ignoring type annotations) containing `needle`,
    /// used to locate positional record constructor calls for `remove_field`.
    fn check_value_bodies_matching(&mut self, m: usize, needle: &str) {
        let root = self.modules[m].root;
        let source = self.modules[m].source;
        let mut cursor = root.walk();
        let names: Vec<&'t str> = root
            .named_children(&mut cursor)
            .filter(|c| c.kind() == "value_declaration" && contains_ident(text(*c, source), needle))
            .filter_map(|c| declared_name(c, source))
            .collect();
        for name in names {
            self.check_value(m, name);
        }
    }

    fn check_all_module_values(&mut self, m: usize) {
        let root = self.modules[m].root;
        let source = self.modules[m].source;
        let mut cursor = root.walk();
        let names: Vec<&'t str> = root
            .named_children(&mut cursor)
            .filter(|c| c.kind() == "value_declaration")
            .filter_map(|c| declared_name(c, source))
            .collect();
        for name in names {
            self.check_value(m, name);
        }
    }

    fn record_alias_metadata(
        &mut self,
        m: usize,
        name: &str,
        tmpl: &Template,
        state: &mut ScopeState,
    ) {
        if self.type_has_open_target_record(&tmpl.body, &mut HashSet::new()) {
            let key = (m, Name::from(name));
            if state.watched_types.insert(key.clone()) {
                state.pending_watched_types.push(key);
            }
        }
        self.record_closed_record_shapes(m, name, &tmpl.body, state);
    }

    fn record_closed_record_shapes(
        &mut self,
        m: usize,
        owner_name: &str,
        ty: &Ty,
        state: &mut ScopeState,
    ) {
        if let Ty::Record(r) = self.prune(ty) {
            if r.row.is_none()
                && r.fields
                    .binary_search_by(|f| f.name.as_ref().cmp(self.field.as_ref()))
                    .is_ok()
            {
                let shape: Vec<Name> = r.fields.iter().map(|f| f.name.clone()).collect();
                let entry = state.closed_shapes.entry(shape.clone()).or_default();
                if !entry.contains(&m) {
                    entry.push(m);
                }
                let oentry = state
                    .owner_shapes
                    .entry((m, Name::from(owner_name)))
                    .or_default();
                if !oentry.contains(&shape) {
                    oentry.push(shape);
                }
            }
        }
    }

    fn type_has_open_target_record(&mut self, ty: &Ty, seen: &mut HashSet<usize>) -> bool {
        match self.prune(ty) {
            Ty::Record(r) => {
                let ptr = Rc::as_ptr(&r) as usize;
                if !seen.insert(ptr) {
                    return false;
                }
                if r.row.is_some()
                    && r.fields
                        .binary_search_by(|f| f.name.as_ref().cmp(self.field.as_ref()))
                        .is_ok()
                {
                    return true;
                }
                r.fields
                    .iter()
                    .any(|f| self.type_has_open_target_record(&f.ty, seen))
                    || r.row
                        .as_ref()
                        .is_some_and(|row| self.type_has_open_target_record(row, seen))
            }
            Ty::Con(c) => {
                let ptr = Rc::as_ptr(&c) as usize;
                seen.insert(ptr)
                    && c.args
                        .iter()
                        .any(|t| self.type_has_open_target_record(t, seen))
            }
            Ty::Fun(f) => {
                let ptr = Rc::as_ptr(&f) as usize;
                seen.insert(ptr)
                    && (self.type_has_open_target_record(&f.param, seen)
                        || self.type_has_open_target_record(&f.ret, seen))
            }
            Ty::Tuple(t) => {
                let ptr = Rc::as_ptr(&t) as usize;
                seen.insert(ptr)
                    && t.elems
                        .iter()
                        .any(|e| self.type_has_open_target_record(e, seen))
            }
            Ty::Var(_) | Ty::Unit | Ty::Unknown => false,
        }
    }

    /// True when a function's type contains an open or anonymous record carrying `self.field`,
    /// so callers that do not themselves spell `self.field` can still unify its slot.
    fn scheme_needs_watch(&mut self, ty: &Ty) -> bool {
        let mut seen = HashSet::new();
        self.ty_needs_watch(ty, &mut seen)
    }

    fn ty_needs_watch(&mut self, ty: &Ty, seen: &mut HashSet<usize>) -> bool {
        match self.prune(ty) {
            Ty::Record(r) => {
                let ptr = Rc::as_ptr(&r) as usize;
                if self.not_watchable.contains(&ptr) || !seen.insert(ptr) {
                    return false;
                }
                if let Ok(idx) = r
                    .fields
                    .binary_search_by(|f| f.name.as_ref().cmp(self.field.as_ref()))
                {
                    let f = &r.fields[idx];
                    if r.row.is_some() {
                        return true;
                    }
                    if f.slot != NO_SLOT {
                        let root = self.find(f.slot);
                        if !self.slot_is_named[root as usize] {
                            return true;
                        }
                    }
                }
                let watch = r.fields.iter().any(|f| self.ty_needs_watch(&f.ty, seen))
                    || r.row
                        .as_ref()
                        .is_some_and(|row| self.ty_needs_watch(row, seen));
                if !watch && !r.has_vars {
                    self.not_watchable.insert(ptr);
                }
                watch
            }
            Ty::Con(c) => {
                let ptr = Rc::as_ptr(&c) as usize;
                if self.not_watchable.contains(&ptr) || !seen.insert(ptr) {
                    return false;
                }
                let watch = c.args.iter().any(|t| self.ty_needs_watch(t, seen));
                if !watch && !c.has_vars {
                    self.not_watchable.insert(ptr);
                }
                watch
            }
            Ty::Fun(f) => {
                let ptr = Rc::as_ptr(&f) as usize;
                if self.not_watchable.contains(&ptr) || !seen.insert(ptr) {
                    return false;
                }
                let watch =
                    self.ty_needs_watch(&f.param, seen) || self.ty_needs_watch(&f.ret, seen);
                if !watch && !f.has_vars {
                    self.not_watchable.insert(ptr);
                }
                watch
            }
            Ty::Tuple(t) => {
                let ptr = Rc::as_ptr(&t) as usize;
                if self.not_watchable.contains(&ptr) || !seen.insert(ptr) {
                    return false;
                }
                let watch = t.elems.iter().any(|e| self.ty_needs_watch(e, seen));
                if !watch && !t.has_vars {
                    self.not_watchable.insert(ptr);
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

    fn new_slot(&mut self) -> u32 {
        self.slots.push(self.slots.len() as u32);
        self.slot_is_named.push(false);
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
            self.slot_is_named[low as usize] |= self.slot_is_named[high as usize];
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
            if tracing::enabled!(tracing::Level::DEBUG) {
                let place = self
                    .current
                    .map(|(m, node)| self.place_of(m, node))
                    .unwrap_or_default();
                let (a, b) = (self.show(a), self.show(b));
                tracing::debug!("field inference: at {place}, {a} does not unify with {b}");
            }
            self.taint();
        }
    }

    /// A type as Elm writes it, for the log
    fn show(&mut self, ty: &Ty) -> String {
        match self.prune(ty) {
            Ty::Var(v) => {
                let cell = &self.vars[v as usize];
                let name = cell.name.as_deref().unwrap_or("t");
                format!("{}{}{}", if cell.rigid { "'" } else { "" }, name, v)
            }
            Ty::Con(c) => {
                let args: Vec<String> = c.args.iter().map(|t| self.show(t)).collect();
                if args.is_empty() {
                    format!("{}.{}", c.module, c.name)
                } else {
                    format!("({}.{} {})", c.module, c.name, args.join(" "))
                }
            }
            Ty::Fun(f) => format!("({} -> {})", self.show(&f.param), self.show(&f.ret)),
            Ty::Tuple(t) => {
                let parts: Vec<String> = t.elems.iter().map(|t| self.show(t)).collect();
                format!("( {} )", parts.join(", "))
            }
            Ty::Unit => "()".to_string(),
            Ty::Record(r) => {
                let fields: Vec<String> = r
                    .fields
                    .iter()
                    .map(|f| format!("{} : {}", f.name, self.show(&f.ty)))
                    .collect();
                let row = r
                    .row
                    .as_ref()
                    .map(|row| format!("{} | ", self.show(row)))
                    .unwrap_or_default();
                format!("{{ {}{} }}", row, fields.join(", "))
            }
            Ty::Unknown => "?".to_string(),
        }
    }

    fn unify(&mut self, a: &Ty, b: &Ty) -> bool {
        let a = self.prune(a);
        let b = self.prune(b);
        match (&a, &b) {
            (Ty::Unknown, _) | (_, Ty::Unknown) => true,
            (Ty::Var(x), Ty::Var(y)) if x == y => true,
            (Ty::Var(x), _) if !self.vars[*x as usize].rigid => self.bind(*x, &b),
            (_, Ty::Var(y)) if !self.vars[*y as usize].rigid => self.bind(*y, &a),
            (Ty::Con(x), Ty::Con(y)) => {
                if Rc::ptr_eq(x, y) {
                    return true;
                }
                if x.module != y.module || x.name != y.name || x.args.len() != y.args.len() {
                    return false;
                }
                let mut ok = true;
                for (p, q) in x.args.iter().zip(y.args.iter()) {
                    ok &= self.unify(p, q);
                }
                ok
            }
            (Ty::Fun(x), Ty::Fun(y)) => {
                if Rc::ptr_eq(x, y) {
                    return true;
                }
                let params = self.unify(&x.param, &y.param);
                self.unify(&x.ret, &y.ret) && params
            }
            (Ty::Tuple(x), Ty::Tuple(y)) => {
                if Rc::ptr_eq(x, y) {
                    return true;
                }
                if x.elems.len() != y.elems.len() {
                    return false;
                }
                let mut ok = true;
                for (p, q) in x.elems.iter().zip(y.elems.iter()) {
                    ok &= self.unify(p, q);
                }
                ok
            }
            (Ty::Unit, Ty::Unit) => true,
            (Ty::Record(x), Ty::Record(y)) => {
                if Rc::ptr_eq(x, y) {
                    return true;
                }
                self.unify_records(x, y)
            }
            _ => false,
        }
    }

    /// Bind `var` to `ty`, unless `ty` holds it, and lower the levels in `ty` to its level
    fn bind(&mut self, var: u32, ty: &Ty) -> bool {
        let level = self.vars[var as usize].level;
        if ty.has_vars() && self.occurs(var, ty, level) {
            return false;
        }
        self.min_bound_var = self.min_bound_var.min(var);
        self.vars[var as usize].link = Some(ty.clone());
        true
    }

    fn occurs(&mut self, var: u32, ty: &Ty, level: u32) -> bool {
        if !ty.has_vars() {
            return false;
        }
        match self.prune(ty) {
            Ty::Var(v) => {
                if v == var {
                    return true;
                }
                let cell = &mut self.vars[v as usize];
                cell.level = cell.level.min(level);
                false
            }
            Ty::Con(c) => c.has_vars && c.args.iter().any(|t| self.occurs(var, t, level)),
            Ty::Fun(f) => {
                f.has_vars && (self.occurs(var, &f.param, level) || self.occurs(var, &f.ret, level))
            }
            Ty::Tuple(t) => t.has_vars && t.elems.iter().any(|t| self.occurs(var, t, level)),
            Ty::Record(r) => {
                r.has_vars
                    && (r.fields.iter().any(|f| self.occurs(var, &f.ty, level))
                        || r.row
                            .as_ref()
                            .is_some_and(|row| self.occurs(var, row, level)))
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
                    match &r.row {
                        Some(row) => current = self.prune(row),
                        None => return None,
                    }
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

    fn unify_records(&mut self, a: &RecordTy, b: &RecordTy) -> bool {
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
                    ok &= self.unify(&x.ty, &y.ty);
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
        self.substitute_cow(ty, map).unwrap_or_else(|| ty.clone())
    }

    fn substitute_cow(&mut self, ty: &Ty, map: &HashMap<u32, Ty>) -> Option<Ty> {
        if !ty.has_vars() {
            return None;
        }
        let pruned = self.prune(ty);
        let pruned_changed = !matches!((ty, &pruned), (Ty::Var(a), Ty::Var(b)) if a == b)
            && matches!(ty, Ty::Var(_));
        match pruned {
            Ty::Var(v) => map.get(&v).cloned().or(pruned_changed.then_some(Ty::Var(v))),
            Ty::Con(c) => {
                if !c.has_vars {
                    return pruned_changed.then_some(Ty::Con(c));
                }
                let mut changed = false;
                let mut new_args: Option<Vec<Ty>> = None;
                for (i, arg) in c.args.iter().enumerate() {
                    if let Some(sub) = self.substitute_cow(arg, map) {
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
                    pruned_changed.then_some(Ty::Con(c))
                }
            }
            Ty::Fun(f) => {
                if !f.has_vars {
                    return pruned_changed.then_some(Ty::Fun(f));
                }
                let p = self.substitute_cow(&f.param, map);
                let r = self.substitute_cow(&f.ret, map);
                if p.is_some() || r.is_some() {
                    Some(fun(
                        p.unwrap_or_else(|| f.param.clone()),
                        r.unwrap_or_else(|| f.ret.clone()),
                    ))
                } else {
                    pruned_changed.then_some(Ty::Fun(f))
                }
            }
            Ty::Tuple(t) => {
                if !t.has_vars {
                    return pruned_changed.then_some(Ty::Tuple(t));
                }
                let mut changed = false;
                let mut new_elems: Option<Vec<Ty>> = None;
                for (i, elem) in t.elems.iter().enumerate() {
                    if let Some(sub) = self.substitute_cow(elem, map) {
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
                    pruned_changed.then_some(Ty::Tuple(t))
                }
            }
            Ty::Record(r) => {
                if !r.has_vars {
                    return pruned_changed.then_some(Ty::Record(r));
                }
                let mut changed = false;
                let mut new_fields: Option<Vec<Field>> = None;
                for (i, f) in r.fields.iter().enumerate() {
                    if let Some(sub) = self.substitute_cow(&f.ty, map) {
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
                    .and_then(|row| self.substitute_cow(row, map));
                if changed || new_row.is_some() {
                    let fields = new_fields.unwrap_or_else(|| r.fields.clone());
                    let row = new_row.or_else(|| r.row.clone());
                    Some(record_sorted(fields, row))
                } else {
                    pruned_changed.then_some(Ty::Record(r))
                }
            }
            other => pruned_changed.then_some(other),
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
            return (scheme.ty.clone(), HashMap::new());
        }
        let mut map = HashMap::new();
        let mut names = HashMap::new();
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
            let mut seen = HashSet::new();
            self.free_vars(ty, &mut quantified, &mut seen);
            let level = self.level;
            quantified.retain(|v| self.vars[*v as usize].level > level);
        }
        Scheme {
            quantified,
            ty: ty.clone(),
            tainted,
        }
    }

    fn free_vars(&mut self, ty: &Ty, vars: &mut Vec<u32>, seen: &mut HashSet<u32>) {
        if !ty.has_vars() {
            return;
        }
        match self.prune(ty) {
            Ty::Var(v) => {
                if seen.insert(v) {
                    vars.push(v);
                }
            }
            Ty::Con(c) => {
                if c.has_vars {
                    c.args.iter().for_each(|t| self.free_vars(t, vars, seen));
                }
            }
            Ty::Fun(f) => {
                if f.has_vars {
                    self.free_vars(&f.param, vars, seen);
                    self.free_vars(&f.ret, vars, seen);
                }
            }
            Ty::Tuple(t) => {
                if t.has_vars {
                    t.elems.iter().for_each(|t| self.free_vars(t, vars, seen));
                }
            }
            Ty::Record(r) => {
                if r.has_vars {
                    r.fields
                        .iter()
                        .for_each(|f| self.free_vars(&f.ty, vars, seen));
                    if let Some(row) = &r.row {
                        self.free_vars(row, vars, seen);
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
        let mut imports: Vec<&Import> = module.imports.iter().collect();
        if last_import_wins {
            imports.reverse();
        }
        imports.into_iter().find_map(|import| {
            if qualifier.is_some_and(|q| !import.answers_to(q)) {
                return None;
            }
            let target = self.module_named(m, &import.module)?;
            visible(&self.modules[target], Some(import)).then_some(target)
        })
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

    fn convert(&mut self, m: usize, node: Node<'t>, vars: &mut TypeVars, owner: &Owner) -> Ty {
        let source = self.modules[m].source;
        match node.kind() {
            "type_expression" => {
                let parts: Vec<Node> = named_children(node)
                    .into_iter()
                    .filter(|c| is_type_node(*c))
                    .collect();
                let mut types: Vec<Ty> = parts
                    .iter()
                    .map(|p| self.convert(m, *p, vars, owner))
                    .collect();
                let Some(mut ty) = types.pop() else {
                    vars.tainted = true;
                    return Ty::Unknown;
                };
                while let Some(param) = types.pop() {
                    ty = fun(param, ty);
                }
                ty
            }
            "type_ref" => {
                let Some(name_node) = child_of_kind(node, "upper_case_qid") else {
                    vars.tainted = true;
                    return Ty::Unknown;
                };
                let args: Vec<Ty> = named_children(node)
                    .into_iter()
                    .filter(|c| is_type_node(*c))
                    .map(|c| self.convert(m, c, vars, owner))
                    .collect();
                let full = text(name_node, source);
                let (qualifier, name) = split_qualified(full);
                match self.type_named(m, qualifier, name, args) {
                    Some((ty, tainted)) => {
                        vars.tainted |= tainted;
                        ty
                    }
                    None => {
                        tracing::debug!(
                            "field inference: at {}, no type `{full}`",
                            self.place_of(m, node)
                        );
                        vars.tainted = true;
                        Ty::Unknown
                    }
                }
            }
            "type_variable" => self.type_variable(text(node, source), vars),
            "record_type" => {
                let row = node
                    .child_by_field_name("baseRecord")
                    .map(|base| self.type_variable(text(base, source), vars));
                let mut fields = Vec::new();
                for field_type in field_children(node, "fieldType") {
                    let (Some(name), Some(ty)) = (
                        field_type.child_by_field_name("name"),
                        field_type.child_by_field_name("typeExpression"),
                    ) else {
                        continue;
                    };
                    let field_name = text(name, source);
                    let slot = if field_name == &*self.field {
                        let s = self.new_slot();
                        self.declare(m, name, node, owner, s);
                        s
                    } else {
                        NO_SLOT
                    };
                    let ty = self.convert(m, ty, vars, owner);
                    fields.push(Field {
                        name: field_name.into(),
                        ty,
                        slot,
                    });
                }
                record(fields, row)
            }
            "tuple_type" => {
                if node.child_by_field_name("unitExpr").is_some() {
                    return Ty::Unit;
                }
                let types = field_children(node, "typeExpression")
                    .into_iter()
                    .map(|t| self.convert(m, t, vars, owner))
                    .collect();
                tuple(types)
            }
            "unit_expr" => Ty::Unit,
            _ => {
                vars.tainted = true;
                Ty::Unknown
            }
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
    fn declare(&mut self, m: usize, name: Node<'t>, container: Node<'t>, owner: &Owner, slot: u32) {
        if self.is_project(m) {
            if matches!(owner, Owner::Alias(_, _) | Owner::Union(_, _)) {
                let root = self.find(slot);
                self.slot_is_named[root as usize] = true;
            }
            self.occurrences.push(Occurrence {
                module: m,
                node: name,
                owner: owner.clone(),
                slot,
                declaration: None,
                container,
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
            let pkg_before = self.package_slots.len();
            let template = self.alias_template(target, name)?;
            if !self.is_project(target) && self.package_slots.len() > pkg_before {
                self.package_field_aliases.push(Name::from(name));
            }
            if template.params.len() != args.len() {
                return None;
            }
            if template.params.is_empty() {
                return Some((template.body.clone(), template.tainted));
            }
            let map = template.params.iter().copied().zip(args).collect();
            let body = template.body.clone();
            return Some((self.substitute(&body, &map), template.tainted));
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
        let declaration = *self.modules[m].body().aliases.get(name)?;
        let source = self.modules[m].source;
        let mut vars = TypeVars::new(NewVars::Generic);
        let mut params = Vec::new();
        for param in field_children(declaration, "typeVariable") {
            if let Ty::Var(v) = self.type_variable(text(param, source), &mut vars) {
                params.push(v);
            }
        }
        let owner = Owner::Alias(self.modules[m].name.clone(), name.into());
        let body_node = declaration.child_by_field_name("typeExpression")?;
        let pkg_before = self.package_slots.len();
        let body = self.convert(m, body_node, &mut vars, &owner);
        if !self.is_project(m) && self.package_slots.len() > pkg_before {
            self.package_field_aliases.push(Name::from(name));
        }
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
        Some(template)
    }

    fn union_template(&mut self, m: usize, name: &str) -> Option<Rc<UnionTemplate>> {
        let key = (m, Name::from(name));
        if let Some(found) = self.unions.get(&key) {
            return found.clone();
        }
        self.unions.insert(key.clone(), None);
        let declaration = *self.modules[m].body().unions.get(name)?;
        let source = self.modules[m].source;
        let mut vars = TypeVars::new(NewVars::Generic);
        let mut params = Vec::new();
        for param in field_children(declaration, "typeName") {
            if let Ty::Var(v) = self.type_variable(text(param, source), &mut vars) {
                params.push(v);
            }
        }
        let owner = Owner::Union(self.modules[m].name.clone(), name.into());
        let mut variants = HashMap::new();
        for variant in field_children(declaration, "unionVariant") {
            let Some(variant_name) = variant.child_by_field_name("name") else {
                continue;
            };
            let args = named_children(variant)
                .into_iter()
                .filter(|c| is_type_node(*c))
                .map(|c| self.convert(m, c, &mut vars, &owner))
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
        let (annotation, declaration) = (value.annotation, value.declaration);
        if let Some(annotation) = annotation {
            let mut vars = TypeVars::new(NewVars::Generic);
            let ty = self.convert(m, annotation, &mut vars, &Owner::Annotation);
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
            return Some(scheme);
        }
        let declaration = declaration?;
        self.checked.insert(key.clone());
        let saved = self.enter_top_level();
        self.current = Some((m, declaration));
        let placeholder = self.fresh();
        self.values
            .insert(key.clone(), ValueState::InProgress(placeholder.clone()));
        let index = self.begin_declaration();
        let ty = self.infer_function(m, declaration);
        self.unify_or_taint(&placeholder, &ty);
        let tainted = self.tainted[index].is_some();
        self.declaration_stack.pop();
        self.level = 0;
        let scheme = Rc::new(self.generalize(&ty, tainted));
        self.leave_top_level(saved);
        self.values.insert(key, ValueState::Done(scheme.clone()));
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
        let (annotated, declaration) = (value.annotation.is_some(), value.declaration);
        if !annotated {
            self.value_scheme(m, name);
            return;
        }
        let Some(declaration) = declaration else {
            return;
        };
        self.checked.insert(key);
        let Some(scheme) = self.value_scheme(m, name) else {
            return;
        };
        let vars_mark = self.vars.len() as u32;
        let cache_sizes = (self.aliases.len(), self.unions.len(), self.values.len());
        let prev_min_bound = self.min_bound_var;
        self.min_bound_var = u32::MAX;

        let saved = self.enter_top_level();
        self.current = Some((m, declaration));
        let index = self.begin_declaration();
        if scheme.tainted {
            self.tainted[index] = Some((m, declaration));
        }
        let (expected, names) = self.instantiate_rigid(&scheme);
        self.type_scopes.push(names);
        let ty = self.infer_function(m, declaration);
        self.unify_or_taint(&ty, &expected);
        self.declaration_stack.pop();
        self.leave_top_level(saved);

        let touched = self.min_bound_var;
        self.min_bound_var = prev_min_bound.min(touched);
        if touched >= vars_mark
            && (self.aliases.len(), self.unions.len(), self.values.len()) == cache_sizes
        {
            self.vars.truncate(vars_mark as usize);
        }
    }

    fn begin_declaration(&mut self) -> usize {
        self.tainted.push(None);
        let index = self.tainted.len() - 1;
        self.declaration_stack.push(index);
        index
    }

    /// A top level declaration sees none of the locals of the one that asked for it
    fn enter_top_level(&mut self) -> TopLevel<'t> {
        let saved = TopLevel {
            level: self.level,
            scopes: std::mem::take(&mut self.scopes),
            type_scopes: std::mem::take(&mut self.type_scopes),
            current: self.current.take(),
        };
        self.level = 1;
        saved
    }

    fn leave_top_level(&mut self, saved: TopLevel<'t>) {
        self.level = saved.level;
        self.scopes = saved.scopes;
        self.type_scopes = saved.type_scopes;
        self.current = saved.current;
    }

    // --- expressions

    /// The type of a function declaration `f x y = body`, or of a value
    fn infer_function(&mut self, m: usize, declaration: Node<'t>) -> Ty {
        let Some(body) = declaration.child_by_field_name("body") else {
            return self.unknown();
        };
        self.scopes.push(HashMap::new());
        let mut params = Vec::new();
        if let Some(left) = declaration.child_by_field_name("functionDeclarationLeft") {
            for pattern in field_children(left, "pattern") {
                let ty = self.fresh();
                self.bind_pattern(m, pattern, &ty);
                params.push(ty);
            }
        }
        let mut ty = self.infer(m, body);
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
    fn value_type(&mut self, m: usize, full: &str, use_node: Node<'t>) -> Ty {
        let (qualifier, name) = split_qualified(full);
        if qualifier.is_none() {
            if let Some(local) = self.lookup_local(name) {
                if let Some(binder) = local.binder {
                    self.occurrences[binder].bound.push(use_node);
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
                        .push(((target, Name::from(name)), (m, use_node)));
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
            None => {
                tracing::debug!(
                    "field inference: at {}, no value `{full}`",
                    self.place_of(m, use_node)
                );
                self.taint();
                Ty::Unknown
            }
        }
    }

    fn infer(&mut self, m: usize, node: Node<'t>) -> Ty {
        let outer = self.current.replace((m, node));
        let ty = self.infer_here(m, node);
        self.current = outer;
        ty
    }

    fn infer_here(&mut self, m: usize, node: Node<'t>) -> Ty {
        let source = self.modules[m].source;
        match node.kind() {
            "value_expr" => {
                let Some(name) = node.child_by_field_name("name") else {
                    return self.unknown();
                };
                self.value_type(m, text(name, source), name)
            }
            "function_call_expr" => {
                let Some(target) = node.child_by_field_name("target") else {
                    return self.unknown();
                };
                let mut ty = self.infer(m, target);
                for arg in field_children(node, "arg") {
                    let arg_ty = self.infer(m, arg);
                    ty = self.apply(&ty, &arg_ty);
                }
                ty
            }
            "bin_op_expr" => self.infer_operators(m, node),
            "field_access_expr" => {
                let (Some(target), Some(field)) = (
                    node.child_by_field_name("target"),
                    last_child_of_kind(node, "lower_case_identifier"),
                ) else {
                    return self.unknown();
                };
                let target_ty = self.infer(m, target);
                let field_name = text(field, source);
                let slot = self.use_field(m, field, node);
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
            }
            "field_accessor_function_expr" => {
                let Some(field) = child_of_kind(node, "lower_case_identifier") else {
                    return self.unknown();
                };
                let (taken, field_ty) = self.record_with(m, field, node);
                fun(taken, field_ty)
            }
            "record_expr" => {
                let mut fields = Vec::new();
                for field in field_children(node, "field") {
                    let Some(name) = field.child_by_field_name("name") else {
                        continue;
                    };
                    let slot = self.use_field(m, name, node);
                    let ty = match field.child_by_field_name("expression") {
                        Some(expression) => self.infer(m, expression),
                        None => self.unknown(),
                    };
                    fields.push(Field {
                        name: text(name, source).into(),
                        ty,
                        slot,
                    });
                }
                match node.child_by_field_name("baseRecord") {
                    Some(base) => {
                        let base_name =
                            child_of_kind(base, "lower_case_identifier").unwrap_or(base);
                        let base_ty = self.value_type(m, text(base_name, source), base_name);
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
            }
            "list_expr" => {
                let element = self.fresh();
                for item in field_children(node, "exprList") {
                    let ty = self.infer(m, item);
                    self.unify_or_taint(&element, &ty);
                }
                con("List", "List", vec![element])
            }
            "tuple_expr" => {
                let types = field_children(node, "expr")
                    .into_iter()
                    .map(|e| self.infer(m, e))
                    .collect();
                tuple(types)
            }
            "parenthesized_expr" => match node.child_by_field_name("expression") {
                Some(inner) => self.infer(m, inner),
                None => self.unknown(),
            },
            "anonymous_function_expr" => {
                self.scopes.push(HashMap::new());
                let mut params = Vec::new();
                for pattern in field_children(node, "param") {
                    let ty = self.fresh();
                    self.bind_pattern(m, pattern, &ty);
                    params.push(ty);
                }
                let mut ty = match node.child_by_field_name("expr") {
                    Some(body) => self.infer(m, body),
                    None => self.unknown(),
                };
                self.scopes.pop();
                while let Some(param) = params.pop() {
                    ty = fun(param, ty);
                }
                ty
            }
            "if_else_expr" => {
                let parts = field_children(node, "exprList");
                let result = self.fresh();
                let bool_ty = con("Basics", "Bool", Vec::new());
                for (index, part) in parts.iter().enumerate() {
                    let ty = self.infer(m, *part);
                    if index % 2 == 0 && index + 1 < parts.len() {
                        self.unify_or_taint(&ty, &bool_ty);
                    } else {
                        self.unify_or_taint(&result, &ty);
                    }
                }
                result
            }
            "case_of_expr" => {
                let scrutinee = match node.child_by_field_name("expr") {
                    Some(expr) => self.infer(m, expr),
                    None => self.unknown(),
                };
                let result = self.fresh();
                for branch in field_children(node, "branch") {
                    self.scopes.push(HashMap::new());
                    if let Some(pattern) = branch.child_by_field_name("pattern") {
                        self.bind_pattern(m, pattern, &scrutinee);
                    }
                    if let Some(expr) = branch.child_by_field_name("expr") {
                        let ty = self.infer(m, expr);
                        self.unify_or_taint(&result, &ty);
                    }
                    self.scopes.pop();
                }
                result
            }
            "let_in_expr" => self.infer_let(m, node),
            "negate_expr" => {
                let inner = named_children(node)
                    .into_iter()
                    .rfind(|c| c.kind() != "operator_identifier");
                match inner {
                    Some(inner) => self.infer(m, inner),
                    None => self.unknown(),
                }
            }
            "number_constant_expr" => {
                if text(node, source).contains('.') {
                    con("Basics", "Float", Vec::new())
                } else {
                    self.fresh()
                }
            }
            "string_constant_expr" => con("String", "String", Vec::new()),
            "char_constant_expr" => con("Char", "Char", Vec::new()),
            "unit_expr" => Ty::Unit,
            "operator_as_function_expr" => match node.child_by_field_name("operator") {
                Some(op) => self.operator_type(m, text(op, source)),
                None => self.unknown(),
            },
            _ => self.unknown(),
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
    fn infer_operators(&mut self, m: usize, node: Node<'t>) -> Ty {
        let source = self.modules[m].source;
        let mut operands: Vec<Ty> = Vec::new();
        let mut operators: Vec<(Ty, u32, bool)> = Vec::new();
        for part in field_children(node, "part") {
            if part.kind() != "operator" {
                let ty = self.infer(m, part);
                operands.push(ty);
                continue;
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
        }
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
    fn use_field(&mut self, m: usize, name: Node<'t>, container: Node<'t>) -> u32 {
        if text(name, self.modules[m].source) == &*self.field {
            let slot = self.new_slot();
            self.occurrences.push(Occurrence {
                module: m,
                node: name,
                owner: Owner::Use,
                slot,
                declaration: self.declaration_stack.last().copied(),
                container,
                bound: Vec::new(),
            });
            slot
        } else {
            NO_SLOT
        }
    }

    /// The type of a record with the field that an access at `node` takes, and that field's type
    fn record_with(&mut self, m: usize, field: Node<'t>, node: Node<'t>) -> (Ty, Ty) {
        let ty = self.fresh();
        let taken = Field {
            name: text(field, self.modules[m].source).into(),
            ty: ty.clone(),
            slot: self.use_field(m, field, node),
        };
        let row = self.fresh();
        (record(vec![taken], Some(row)), ty)
    }

    fn infer_let(&mut self, m: usize, node: Node<'t>) -> Ty {
        let source = self.modules[m].source;
        let mut annotations: HashMap<Name, Node<'t>> = HashMap::new();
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
        self.scopes.push(HashMap::new());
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
                    let ty = self.convert(m, *annotation, &mut vars, &Owner::Annotation);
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
                        Some(body) => self.infer(m, body),
                        None => Ty::Unknown,
                    };
                    self.scopes.push(HashMap::new());
                    self.bind_pattern(m, pattern, &ty);
                    let scope = self.scopes.pop().expect("the pattern's scope");
                    let mut scope: Vec<(Name, Local)> = scope.into_iter().collect();
                    scope.sort_by(|a, b| a.0.cmp(&b.0));
                    bound.extend(scope);
                } else {
                    let ty = self.infer_function(m, declaration);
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
            let ty = self.infer_function(m, declaration);
            self.unify_or_taint(&ty, &expected);
            self.type_scopes.pop();
            self.level = level;
        }

        let ty = match node.child_by_field_name("body") {
            Some(body) => self.infer(m, body),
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

    fn bind_pattern(&mut self, m: usize, node: Node<'t>, ty: &Ty) {
        let outer = self.current.replace((m, node));
        self.bind_pattern_here(m, node, ty);
        self.current = outer;
    }

    fn bind_pattern_here(&mut self, m: usize, node: Node<'t>, ty: &Ty) {
        let source = self.modules[m].source;
        match node.kind() {
            "pattern" => {
                if let Some(child) = node.child_by_field_name("child") {
                    self.bind_pattern(m, child, ty);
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
                    let slot = self.use_field(m, name, node);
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
                    self.bind_pattern(m, part, &part_ty);
                }
            }
            "union_pattern" | "nullary_constructor_argument_pattern" => {
                let constructor = node
                    .child_by_field_name("constructor")
                    .or_else(|| child_of_kind(node, "upper_case_qid"));
                let args = field_children(node, "argPattern");
                let mut constructor_ty = match constructor {
                    Some(constructor) => self.value_type(m, text(constructor, source), constructor),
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
                    self.bind_pattern(m, arg, &arg_ty);
                }
                self.unify_or_taint(ty, &constructor_ty);
            }
            "list_pattern" => {
                let element = self.fresh();
                self.unify_or_taint(ty, &con("List", "List", vec![element.clone()]));
                for part in field_children(node, "part") {
                    self.bind_pattern(m, part, &element);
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
                    self.bind_pattern(m, part, &part_ty);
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
        self.place_of(occurrence.module, occurrence.node)
    }

    fn place_of(&self, m: usize, node: Node) -> String {
        let path = url_path(self.modules[m].uri.unwrap_or(""));
        let at = node.start_position();
        format!("{}:{}:{}", path, at.row + 1, at.column + 1)
    }

    fn plan_rename(
        &mut self,
        uri: &str,
        node_id: usize,
        new_name: &str,
    ) -> Result<Vec<FieldEdit>, String> {
        let field = self.field.clone();
        let class = self.one_record(uri, node_id).map_err(|reason| {
            format!("Renaming the field `{field}` is not possible: {reason}. Nothing was changed.")
        })?;

        // The new name must not be one that the records or the bound variables have already
        for &i in &class {
            let o = &self.occurrences[i];
            let source = self.modules[o.module].source;
            if record_has_field(o.container, source, new_name) {
                return Err(format!(
                    "Renaming the field `{field}` to `{new_name}` is not possible: the record at {} already has a field `{new_name}`. Nothing was changed.",
                    self.place(o)
                ));
            }
            if o.container.kind() == "record_pattern"
                && name_is_taken(o.node, source, new_name, &self.modules[o.module])
            {
                return Err(format!(
                    "Renaming the field `{field}` to `{new_name}` is not possible: the pattern at {} binds a variable `{field}`, and `{new_name}` already exists where it is used. Nothing was changed.",
                    self.place(o)
                ));
            }
        }

        let removal = self.uses_of(&class);
        let mut edits = removal.fields;
        edits.extend(removal.bound);
        sort_edits(&mut edits);
        Ok(edits)
    }

    /// Every place of the field that belongs to the record of the field at
    /// the node, whatever other records the values pass through
    fn plan_references(&mut self, uri: &str, node_id: usize) -> Result<Vec<FieldEdit>, String> {
        let field = self.field.clone();
        let class = self.class_of(uri, node_id).map_err(|reason| {
            format!("The server cannot list the uses of the field `{field}`: {reason}")
        })?;
        let removal = self.uses_of(&class);
        let mut edits = removal.fields;
        edits.extend(removal.bound);
        sort_edits(&mut edits);
        Ok(edits)
    }

    /// The uses that removing the field from its record changes, including
    /// uses of the record alias's constructor whose arguments follow its fields.
    fn plan_removal(&mut self, uri: &str, node_id: usize) -> Result<FieldRemoval, String> {
        let field = self.field.clone();
        let refusal = |reason: String| {
            format!("Removing the field `{field}` is not possible: {reason}. Nothing was changed.")
        };
        let class = self.one_record(uri, node_id).map_err(refusal)?;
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
            let order = self.modules[target_m]
                .body()
                .aliases
                .get(&name)
                .and_then(|node| record_type_of(node.child_by_field_name("typeExpression")?))
                .map(|record_node| {
                    let source = self.modules[target_m].source;
                    named_children(record_node)
                        .into_iter()
                        .filter(|c| c.kind() == "field_type")
                        .filter_map(|c| c.child_by_field_name("name"))
                        .map(|n| text(n, source).to_string())
                        .collect::<Vec<_>>()
                });
            if let Some(fields) = order {
                if fields.iter().any(|f| f.as_str() == field.as_ref()) {
                    removal.constructor_fields = fields;
                    removal.constructor_calls = self
                        .constructor_calls
                        .iter()
                        .filter(|((m, called), _)| {
                            self.modules[*m].name == module && *called == name
                        })
                        .filter_map(|(_, (m, node))| {
                            Some(FieldEdit {
                                uri: self.modules[*m].uri?.to_string(),
                                range: range_of(*node),
                            })
                        })
                        .collect();
                    sort_edits(&mut removal.constructor_calls);
                }
            }
        }
        sort_edits(&mut removal.fields);
        sort_edits(&mut removal.bound);
        Ok(removal)
    }

    /// The occurrences of the field in the record of the one at the node,
    /// where that record is the record of a single type of the project and
    /// the server can tell every use of it
    fn one_record(&mut self, uri: &str, node_id: usize) -> Result<Vec<usize>, String> {
        let class = self.class_of(uri, node_id)?;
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
            let at = o.node.start_position();
            (self.modules[o.module].uri, at.row, at.column)
        });
        let Some(first) = unsure.first() else {
            return Ok(());
        };
        let occurrence = &self.occurrences[*first];
        let cause = occurrence
            .declaration
            .and_then(|d| self.tainted[d])
            .map(|(m, node)| {
                let snippet: String = text(node, self.modules[m].source)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(60)
                    .collect();
                format!(
                    ", because it could not type `{}` at {}",
                    snippet,
                    self.place_of(m, node)
                )
            })
            .unwrap_or_default();
        Err(format!(
            "the server could not tell the type of the record at {}{}, so it cannot say whether that use belongs to the same record{}",
            self.place(occurrence),
            match unsure.len() {
                1 => String::new(),
                n => format!(" and at {} more places", n - 1),
            },
            cause
        ))
    }

    /// The occurrences of the field in the record of the one at the node,
    /// where the server can tell every use of it
    fn class_of(&mut self, uri: &str, node_id: usize) -> Result<Vec<usize>, String> {
        let target = self.occurrence_at(uri, node_id)?;
        let root = self.find(self.occurrences[target].slot);
        let class: Vec<usize> = (0..self.occurrences.len())
            .filter(|i| self.find(self.occurrences[*i].slot) == root)
            .collect();
        self.check_sure()?;
        Ok(class)
    }

    fn occurrence_at(&self, uri: &str, node_id: usize) -> Result<usize, String> {
        self.occurrences
            .iter()
            .position(|o| self.modules[o.module].uri == Some(uri) && o.node.id() == node_id)
            .ok_or_else(|| "the server could not read the code around it".to_string())
    }

    /// The field in the record type that the one at the node belongs to. Where
    /// values pass through several, it is the one that the fewest joins lead to.
    fn declaration_of(&self, uri: &str, node_id: usize) -> Result<FieldEdit, String> {
        let mut reached = vec![self.occurrences[self.occurrence_at(uri, node_id)?].slot];
        let mut next = 0;
        while let Some(&slot) = reached.get(next) {
            next += 1;
            let declared = |o: &&Occurrence| o.slot == slot && o.owner != Owner::Use;
            if let Some(o) = self.occurrences.iter().find(declared) {
                return Ok(FieldEdit {
                    uri: self.modules[o.module].uri.unwrap_or("").to_string(),
                    range: range_of(o.node),
                });
            }
            for &(a, b, _) in &self.joins {
                let other = if a == slot { b } else { a };
                if (a == slot || b == slot) && !reached.contains(&other) {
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
                range: range_of(o.node),
            });
            for used in &o.bound {
                removal.bound.push(FieldEdit {
                    uri: uri.clone(),
                    range: range_of(*used),
                });
            }
        }
        removal
    }

    /// The places in the project where the inference joined the slots that lead from `from` to `to`
    fn joined_at(&self, from: u32, to: u32) -> Vec<String> {
        let mut edges: HashMap<u32, Vec<usize>> = HashMap::new();
        for (index, (a, b, _)) in self.joins.iter().enumerate() {
            edges.entry(*a).or_default().push(index);
            edges.entry(*b).or_default().push(index);
        }
        let mut came_by: HashMap<u32, Option<usize>> = HashMap::from([(from, None)]);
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
            if let Some((m, node)) = at {
                if self.is_project(m) {
                    let place = self.place_of(m, node);
                    if !places.contains(&place) {
                        places.push(place);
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

fn last_child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .filter(|c| c.kind() == kind)
        .last();
    found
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
pub(crate) fn collect_pattern_names<'s>(node: Node, source: &'s str, names: &mut Vec<&'s str>) {
    if node.kind() == "lower_pattern" {
        names.push(text(node, source));
        return;
    }
    for child in named_children(node) {
        collect_pattern_names(child, source, names);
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

/// Whether `haystack` contains `needle` as a standalone identifier word (not inside a longer identifier).
fn contains_ident(haystack: &str, needle: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    haystack.match_indices(needle).any(|(at, _)| {
        let before_ok = haystack[..at].chars().next_back().is_none_or(|c| !is_ident(c));
        let after_ok = haystack[at + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident(c));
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
                .map(|(uri, source, tree)| SourceModule { uri, source, tree })
                .collect()
        }

        /// The uses of the field at the first `marker` in `path`, as `path:line:column`
        fn references(&self, path: &str, marker: &str) -> Result<Vec<String>, String> {
            let (uri, point) = self.at(path, marker);
            let edits = field_references(
                &self.modules(),
                std::slice::from_ref(&self.package_dir),
                None,
                &uri,
                point,
            )
            .expect("a field at the marker")?;
            Ok(places(&edits))
        }

        /// What removing the field at the first `marker` in `path` changes
        fn removal(&self, path: &str, marker: &str) -> Result<FieldRemoval, String> {
            let (uri, point) = self.at(path, marker);
            remove_field(
                &self.modules(),
                std::slice::from_ref(&self.package_dir),
                None,
                &uri,
                point,
            )
            .expect("a field at the marker")
        }

        /// The places that renaming the field at the first `marker` in `path` changes
        fn renamed_places(&self, path: &str, marker: &str) -> Vec<String> {
            let (uri, point) = self.at(path, marker);
            let edits = rename_field(
                &self.modules(),
                std::slice::from_ref(&self.package_dir),
                None,
                &uri,
                point,
                "fresh",
            )
            .expect("a field at the marker")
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
                &uri,
                point,
                new_name,
            )
            .expect("a field at the marker")?;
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
            &uri,
            point,
        )
        .expect("definition should resolve through caller");
        assert!(found.uri.ends_with("Account.elm"), "{}", found.uri);
        assert_eq!(found.range.start.line, 4);
    }
}
