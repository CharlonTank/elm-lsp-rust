//! The imports of a module that only the code uses which goes out of it.

use lsp_types::{Position, Range, TextEdit};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range as Span;
use tree_sitter::Node;

use super::declarations::{covers, imports_in, Exposing, Import};
use super::defaults::{is_default_name, DEFAULT_OPERATORS};
use super::move_function::collect_kind;
use super::resolve::{walk, Declared, ModuleView, Namespace, Occurrence, Site};
use super::variant_operations::{code_bytes, code_end};
use super::Workspace;
use crate::field_inference::text;
use crate::parser::range_of;

/// What the imports of a module have only for what goes out of it
#[derive(Default)]
pub(super) struct Unused {
    /// The edits that take out a whole import, or its alias
    pub edits: Vec<TextEdit>,
    /// What the other imports do not have to expose
    pub unlisted: Vec<ImportedItem>,
    /// The modules that it does not import any more
    pub modules: Vec<String>,
}

/// An item that the import of a module exposes
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ImportedItem {
    pub module: String,
    pub item: String,
}

/// What some of the code of a module uses of others
#[derive(Default)]
struct Used<'v> {
    of: HashMap<&'v str, UsedOf<'v>>,
    /// The operators that no default import gives
    operators: HashSet<&'v str>,
    /// Among the names is one that no known module gives
    has_unknown: bool,
}

#[derive(Default)]
struct UsedOf<'v> {
    /// The names that it writes behind a qualifier
    qualified: BTreeSet<&'v str>,
    /// The entries of an exposing list that the names need which it writes bare
    bare: BTreeSet<String>,
}

impl<'v> Used<'v> {
    fn is_qualified(&self, module: &str) -> bool {
        let used = self.of.get(module);
        used.is_some_and(|used| !used.qualified.is_empty())
    }

    /// Whether it has an item from the import of a module
    fn takes(&self, module: &str, item: &str) -> bool {
        if let Some(operator) = item.strip_prefix('(').and_then(|it| it.strip_suffix(')')) {
            return self.operators.contains(operator);
        }
        self.of.get(module).is_some_and(|used| {
            let mut entries = used.bare.iter();
            entries.any(|entry| covers(item, entry) || covers(entry, item))
        })
    }

    /// The same, or it has a name that can be a variant which comes with the item
    fn may_take(&self, module: &str, item: &str) -> bool {
        self.takes(module, item) || (self.has_unknown && item.ends_with("(..)"))
    }

    fn uses(&self, import: &Import) -> bool {
        let module = import.module.as_str();
        let mut items = import.exposing.items().iter();
        self.of.contains_key(module) || items.any(|item| self.takes(module, item))
    }

    /// The same, or it has something that can come with the import
    fn may_use(&self, import: &Import) -> bool {
        let mut items = import.exposing.items().iter();
        let is_open = import.exposing == Exposing::All;
        self.uses(import)
            || items.any(|item| self.may_take(&import.module, item))
            || (is_open && (self.has_unknown || !self.operators.is_empty()))
    }

    /// Takes in what a text can use of an import that `gone` has something
    /// from, where its tree lacks the declarations without a name that goes:
    /// all that the import gives and `gone` does not take
    fn may_be_unread(&mut self, import: &'v Import, gone: &Used, source: &'v str) {
        let module = import.module.as_str();
        self.has_unknown |= import.exposing == Exposing::All;
        for item in import.exposing.items() {
            if !gone.takes(module, item) {
                self.of.entry(module).or_default().bare.insert(item.clone());
            }
        }
        let qualifier = import.alias.as_deref().unwrap_or(module);
        let taken = gone.of.get(module).map(|used| &used.qualified);
        for name in names_behind(qualifier, source) {
            if !taken.is_some_and(|taken| taken.contains(name)) {
                self.of.entry(module).or_default().qualified.insert(name);
            }
        }
    }
}

/// The names that a text has behind a qualifier, in its comments and strings too
fn names_behind<'s>(qualifier: &str, source: &'s str) -> impl Iterator<Item = &'s str> {
    let is_of_name = |c: char| c.is_alphanumeric() || c == '_';
    let dotted = format!("{qualifier}.");
    let ends: Vec<usize> = source
        .match_indices(&dotted)
        .filter(|(at, _)| !source[..*at].ends_with(|c| is_of_name(c) || c == '.'))
        .map(|(at, found)| at + found.len())
        .collect();
    ends.into_iter().filter_map(move |start| {
        let rest = &source[start..];
        let end = rest.find(|c| !is_of_name(c)).unwrap_or(rest.len());
        let (name, behind) = rest.split_at(end);
        // A longer name of a module that begins with this one
        let is_module = name.starts_with(char::is_uppercase) && behind.starts_with('.');
        (!name.is_empty() && !is_module).then_some(name)
    })
}

/// The lines that an import stands on, or `None` where a comment behind it goes
/// on below them
fn rows_of(import: Node, source: &str) -> Option<Span<usize>> {
    let end = code_bytes(import).end;
    let behind = source[end..].lines().next().unwrap_or_default().trim();
    let closes = behind.matches("{-").count() == behind.matches("-}").count();
    let is_whole = closes || behind.starts_with("--");
    is_whole.then(|| import.start_position().row..code_end(import).row + 1)
}

/// The edit that takes lines out of a file, and of the blank lines around them
/// those above
fn without_rows(rows: Span<usize>, source: &str) -> TextEdit {
    let lines: Vec<&str> = source.lines().take(rows.end + 1).collect();
    let is_blank = |row: usize| lines.get(row).is_none_or(|line| line.trim().is_empty());
    let mut first = rows.start;
    while is_blank(rows.end) && first > 0 && is_blank(first - 1) {
        first -= 1;
    }
    let start_of = |row: usize| Position::new(row as u32, 0);
    let range = Range::new(start_of(first), start_of(rows.end));
    TextEdit::new(range, String::new())
}

/// The edit that takes the alias out of an import
fn without_alias(import: Node) -> Option<TextEdit> {
    let name = import.child_by_field_name("moduleName")?;
    let alias = import.child_by_field_name("asClause")?;
    let range = Range::new(range_of(name).end, range_of(alias).end);
    Some(TextEdit::new(range, String::new()))
}

/// Whether a name or an operator goes out of a module, from its place, the
/// module that it comes from, where that is known, and what it is called
type Goes<'a> = &'a dyn Fn(&Range, Option<&str>, Namespace, &str) -> bool;

impl Workspace {
    /// What the imports of a module have only for the names and operators that
    /// go out of it
    pub(super) fn unused_imports(
        &self,
        declared: &BTreeMap<String, Declared>,
        view: &ModuleView,
        goes: Goes,
    ) -> Unused {
        let mut unused = Unused::default();
        let imports = imports_in(&view.tree, &view.source);
        let (gone, mut left) = self.used_of_others(declared, view, goes);
        if !view.is_whole {
            let touched = imports.iter().filter(|(_, import)| gone.uses(import));
            for (_, import) in touched {
                left.may_be_unread(import, &gone, &view.source);
            }
        }
        // The lines of the imports that go, together where they follow each other
        let mut rows: Vec<Span<usize>> = Vec::new();
        for (node, import) in &imports {
            let module = import.module.as_str();
            let is_twice = imports
                .iter()
                .any(|(other, it)| other != node && it.module == module);
            if is_twice || !gone.uses(import) {
                continue;
            }
            if left.may_use(import) {
                let is_alias_unused = gone.is_qualified(module) && !left.is_qualified(module);
                let without = without_alias(*node).filter(|_| is_alias_unused);
                unused.edits.extend(without);
                let items = import.exposing.items().iter();
                let only_gone =
                    items.filter(|item| gone.takes(module, item) && !left.may_take(module, item));
                unused.unlisted.extend(only_gone.map(|item| ImportedItem {
                    module: module.to_string(),
                    item: item.clone(),
                }));
                continue;
            }
            let Some(own) = rows_of(*node, &view.source) else {
                continue;
            };
            match rows.last_mut() {
                Some(last) if last.end == own.start => last.end = own.end,
                _ => rows.push(own),
            }
            unused.modules.push(module.to_string());
        }
        let without = rows
            .into_iter()
            .map(|rows| without_rows(rows, &view.source));
        unused.edits.extend(without);
        unused
    }

    /// What the code of a module uses of others: that which goes, and that
    /// which stays
    fn used_of_others<'v>(
        &self,
        declared: &BTreeMap<String, Declared>,
        view: &'v ModuleView,
        goes: Goes,
    ) -> (Used<'v>, Used<'v>) {
        let (mut gone, mut left) = (Used::default(), Used::default());
        let mut known = HashMap::new();
        let mut visit = |occurrence: Occurrence<'v>, bound: &[&'v str]| {
            let Occurrence {
                namespace,
                qualifier,
                name,
                ..
            } = occurrence;
            let is_local =
                namespace == Namespace::Value && qualifier.is_none() && bound.contains(&name);
            if occurrence.site != Site::Use || is_local {
                return;
            }
            let meant = known
                .entry((qualifier, namespace, name))
                .or_insert_with(|| {
                    let module =
                        self.resolve_occurrence(declared, view.module, &occurrence, &[])?;
                    let own = self.declared_in(declared, module);
                    let entry = own.map(|own| own.entry_for(namespace, name));
                    Some((module, entry.unwrap_or_else(|| name.to_string())))
                });
            let module = meant.as_ref().map(|(module, _)| *module);
            let side = match goes(&occurrence.range, module, namespace, name) {
                true => &mut gone,
                false => &mut left,
            };
            let Some((module, entry)) = meant else {
                side.has_unknown |= qualifier.is_none() && !is_default_name(namespace, name);
                return;
            };
            let of_module = side.of.entry(module).or_default();
            if qualifier.is_some() {
                of_module.qualified.insert(name);
            } else if !of_module.bare.contains(entry) {
                of_module.bare.insert(entry.clone());
            }
        };
        let root = view.tree.root_node();
        walk(root, &view.source, &mut Vec::new(), &mut visit);

        let mut operators = Vec::new();
        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            if child.kind() != "import_clause" {
                collect_kind(child, "operator_identifier", &mut operators);
            }
        }
        for operator in operators {
            let name = text(operator, &view.source);
            if DEFAULT_OPERATORS.contains(&name) {
                continue;
            }
            let side = match goes(&range_of(operator), None, Namespace::Value, name) {
                true => &mut gone,
                false => &mut left,
            };
            side.operators.insert(name);
        }
        (gone, left)
    }
}
