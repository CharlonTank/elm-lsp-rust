//! Scope-aware code actions: missing imports (bare and qualified) and exposing
//! module declarations.

use lsp_types::{Position, Range, TextEdit, Url};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::iter;
use std::path::Path;
use std::sync::Arc;
use tree_sitter::Node;

use super::bindings::{binding_of, node_at};
use super::declarations::{
    covers, exposing_edits, import_edits, in_lines, Exposing, Import, Parts,
};
use super::defaults::{is_default_import, is_default_name, DEFAULT_IMPORTS};
use super::resolve::{split_qid, walk, Declared, Namespace, Occurrence, Site};
use super::{ExposingInfo, ImportInfo, Workspace};
use crate::field_inference::{contains_ident, is_ident_char};
use crate::parallel::in_parallel;
use crate::parser::{range_of, to_point, ElmParser};
use crate::symbol::SymbolKind;

/// A single-file code action produced by `import_fixes` or `expose_fixes`.
#[derive(Debug, PartialEq)]
pub struct CodeFix {
    pub title: String,
    pub edits: Vec<TextEdit>,
}

/// A name that nothing in a module brings into scope, and what would
#[derive(Debug, Clone, PartialEq)]
pub struct MissingName {
    /// As the code writes it, with its qualifier
    pub name: String,
    /// Each as it goes behind the word `import`
    pub imports: Vec<String>,
}

/// The names of a text that Elm does not find
#[derive(Debug, Default)]
pub struct UnknownNames {
    pub missing: Vec<MissingName>,
    /// The qualifiers, with their dots, by which a module names its own
    /// declarations as other modules do. Without them it finds those.
    pub own: Vec<Range>,
}

/// What the names of one text are looked up in
struct Scope<'a> {
    own_module: &'a str,
    declared: Declared,
    /// Those that the text writes and those that every module has
    imports: Vec<ImportInfo>,
}

impl<'a> Scope<'a> {
    fn of(parser: &ElmParser, source: &str, own_module: &'a str) -> Option<Self> {
        let read = Workspace::scan_or_parse_file(parser, source)?;
        let mut imports = read.imports;
        imports.extend(DEFAULT_IMPORTS.iter().cloned());
        Some(Scope {
            own_module,
            declared: Declared::from_symbols(&read.symbols),
            imports,
        })
    }
}

/// The text of a module, with what its names are looked up in
struct ReadText<'a> {
    source: &'a str,
    scope: Scope<'a>,
    parts: Parts,
}

impl<'a> ReadText<'a> {
    fn of(parser: &ElmParser, source: &'a str, own_module: &'a str) -> Option<Self> {
        Some(ReadText {
            source,
            scope: Scope::of(parser, source, own_module)?,
            parts: Parts::of(parser, source),
        })
    }
}

/// A file that can name what a module exposes, and the ways in which it does
struct Reader<'a> {
    text: Arc<str>,
    /// What stands in front of the names
    qualifiers: Vec<&'a str>,
    /// The names that its imports of the module list
    listed: Vec<&'a str>,
    /// Its code, where one of those imports brings every name
    open: Option<Parts>,
}

impl<'a> Reader<'a> {
    fn of(workspace: &'a Workspace, uri: &Url, module: &'a str) -> Option<Self> {
        let mut reader = Reader {
            text: workspace.source_arc(uri.as_str())?,
            qualifiers: Vec::new(),
            listed: Vec::new(),
            open: None,
        };
        let own_name = workspace.get_module_name_from_uri(uri);
        let imports = workspace.modules.get(&own_name);
        let imports: Vec<&ImportInfo> = imports.into_iter().flat_map(|it| &it.imports).collect();
        for import in imports.iter().filter(|it| it.module_name == module) {
            reader.qualifiers.push(import.qualifier());
            match &import.exposing {
                ExposingInfo::All => {
                    reader.open = Some(Parts::of(&workspace.parser, &reader.text));
                }
                ExposingInfo::Explicit(items) => {
                    reader.listed.extend(items.iter().map(String::as_str));
                }
            }
        }
        if reader.qualifiers.is_empty() {
            // Code that is still to get its import calls the module by its whole
            // name or by the last part of that
            let last = module.rsplit('.').next().unwrap_or(module);
            let is_free = |it: &&str| !imports.iter().any(|import| import.qualifier() == *it);
            reader.qualifiers = [module, last].into_iter().filter(is_free).collect();
        }
        Some(reader)
    }

    fn names(&self, name: &str) -> bool {
        let is_behind = |it: &&str| contains_ident(&self.text, &format!("{it}.{name}"));
        self.listed.contains(&name)
            || self.qualifiers.iter().any(is_behind)
            || self.open.as_ref().is_some_and(|parts| {
                let mut codes = parts.codes(&self.text);
                codes.any(|code| contains_bare(code, name))
            })
    }
}

impl Workspace {
    /// The names in `source`, the text of the file at `uri`, that nothing in it
    /// brings into scope. With the text `before` a change, only the
    /// declarations that the change can have left without one are looked at,
    /// and a name that the text before lacks too is left out: a text that
    /// compiled takes it from somewhere this index does not see.
    pub fn unknown_names(&self, uri: &Url, source: &str, before: Option<&str>) -> UnknownNames {
        let own_module = self.get_module_name_from_uri(uri);
        let texts: Vec<&str> = iter::once(source).chain(before).collect();
        let read = in_parallel(&texts, |source| {
            ReadText::of(&self.parser, source, &own_module)
        });
        let mut texts = read.into_iter();
        let Some(after) = texts.next().flatten() else {
            return UnknownNames::default();
        };
        let before = texts.next().flatten();

        let (mut found, own) = match &before {
            None => self.missing_in(&after, |_| true),
            Some(before) => {
                let kept: HashSet<&str> = before.parts.codes(before.source).collect();
                let gone = before.scope.declared.names_not_in(&after.scope.declared);
                self.missing_in(&after, |code| {
                    !kept.contains(code) || gone.iter().any(|name| code.contains(name))
                })
            }
        };
        if let Some(before) = before.filter(|_| !found.is_empty()) {
            let (known, _) = self.missing_in(&before, |code| {
                found.keys().any(|name| code.contains(name.as_str()))
            });
            found.retain(|name, _| !known.contains_key(name));
        }
        let missing = found
            .into_iter()
            .map(|(name, suppliers)| MissingName {
                name,
                imports: suppliers.iter().map(Import::written).collect(),
            })
            .collect();
        UnknownNames { missing, own }
    }

    /// What the module at `uri` has to expose for the code of `files` to find
    /// the declarations `added` to it, each as it goes into its exposing list:
    /// those that this code names and that the list does not have
    pub fn unexposed(&self, uri: &Url, added: &[String], files: &[Url]) -> Vec<String> {
        let own_module = self.get_module_name_from_uri(uri);
        let Some(module) = self.modules.get(&own_module) else {
            return Vec::new();
        };
        let ExposingInfo::Explicit(exposed) = &module.exposing else {
            return Vec::new();
        };
        let readers: Vec<Reader> = files
            .iter()
            .filter_map(|file| Reader::of(self, file, &own_module))
            .collect();
        let is_named = |name: &str| readers.iter().any(|reader| reader.names(name));
        let added = module
            .symbols
            .iter()
            .filter(|symbol| symbol.is_top_level && added.contains(&symbol.name));
        added
            .filter_map(|symbol| {
                let name = &symbol.name;
                let open = format!("{name}(..)");
                let mut variants = symbol.variants.iter();
                if variants.any(|variant| is_named(&variant.name)) || is_named(&open) {
                    Some(open)
                } else {
                    is_named(name).then(|| name.clone())
                }
            })
            .filter(|entry| !exposed.iter().any(|item| covers(item, entry)))
            .collect()
    }

    /// The names that nothing brings into scope in the declarations of a text
    /// that `is_wanted` picks, with what would, and the qualifiers by which it
    /// names itself
    fn missing_in(
        &self,
        text: &ReadText,
        is_wanted: impl Fn(&str) -> bool,
    ) -> (BTreeMap<String, Vec<Import>>, Vec<Range>) {
        let mut found = BTreeMap::new();
        let mut own = Vec::new();
        let mut seen: HashSet<(String, Namespace)> = HashSet::new();
        let stretches = text.parts.wanted(text.source, is_wanted);
        let Some(tree) = self.parser.parse_stretches(text.source, &stretches) else {
            return (found, own);
        };
        let mut visit = |name: Occurrence, bound: &[&str]| {
            let is_local = name.namespace == Namespace::Value
                && name.qualifier.is_none()
                && bound.contains(&name.name);
            if name.site != Site::Use || is_local {
                return;
            }
            if self.is_behind_own_module(&name, &text.scope) {
                own.push(range_of_qualifier(&name));
                return;
            }
            let qualifier = name.qualifier.map(|qualifier| format!("{qualifier}."));
            let written = qualifier.unwrap_or_default() + name.name;
            if seen.insert((written.clone(), name.namespace)) {
                if let Some(suppliers) = self.suppliers(&name, &text.scope) {
                    found.insert(written, suppliers);
                }
            }
        };
        walk(tree.root_node(), text.source, &mut Vec::new(), &mut visit);
        (found, own)
    }

    /// Whether a qualifier says the module that declares the name, in that
    /// module itself, by its own name or by what the project calls it
    fn is_behind_own_module(&self, name: &Occurrence, scope: &Scope) -> bool {
        name.qualifier.is_some_and(|qualifier| {
            scope.declared.has(name.namespace, name.name)
                && !scope.imports.iter().any(|import| {
                    import.alias.as_deref() == Some(qualifier) || import.module_name == qualifier
                })
                && (qualifier == scope.own_module
                    || self.called(qualifier).contains(scope.own_module))
        })
    }

    /// The modules that the project has a name of its own for, as `Attr` for
    /// `Html.Attributes`
    fn called(&self, alias: &str) -> BTreeSet<&str> {
        self.modules
            .values()
            .flat_map(|module| &module.imports)
            .filter(|import| import.alias.as_deref() == Some(alias))
            .map(|import| import.module_name.as_str())
            .collect()
    }

    /// The imports that would bring a name into scope that is no local one, or
    /// `None` where something in the text brings it already.
    fn suppliers(&self, written: &Occurrence, scope: &Scope) -> Option<Vec<Import>> {
        let Occurrence {
            namespace,
            qualifier,
            name,
            ..
        } = *written;
        let imports: Vec<&ImportInfo> = scope.imports.iter().collect();

        let Some(q) = qualifier else {
            if scope.declared.has(namespace, name)
                || is_default_name(namespace, name)
                || self.imports_bring(&imports, name, namespace)
                || (namespace == Namespace::Constructor && self.may_come_open(&imports))
            {
                return None;
            }
            let suppliers = self
                .providers(name, namespace, scope.own_module)
                .into_iter()
                .map(|(module, item)| Import {
                    module,
                    alias: None,
                    exposing: Exposing::These(vec![item]),
                })
                .collect();
            return Some(suppliers);
        };

        if imports.iter().any(|imp| imp.qualifier() == q) {
            return None;
        }
        let called_so = self.called(q);
        let (mut modules, others): (Vec<String>, Vec<String>) = self
            .providers(name, namespace, scope.own_module)
            .into_iter()
            .map(|(module, _)| module)
            .filter(|module| !imports.iter().any(|imp| imp.module_name == *module))
            .partition(|module| module == q || called_so.contains(module.as_str()));
        // What the project calls so comes before a module that only ends in the name
        if modules.is_empty() {
            let suffix = format!(".{q}");
            modules = others;
            modules.retain(|module| module.ends_with(&suffix));
        }
        let suppliers = modules
            .into_iter()
            .map(|module| Import {
                alias: (module != q).then(|| q.to_string()),
                module,
                exposing: Exposing::Nothing,
            })
            .collect();
        Some(suppliers)
    }

    /// Whether an import opens a type of a module that the index does not have
    fn may_come_open(&self, imports: &[&ImportInfo]) -> bool {
        imports.iter().any(|import| {
            let module = &import.module_name;
            let is_known = self.modules.contains_key(module)
                || is_default_import(module)
                || self.packages().module(module).is_some();
            !is_known
                && match &import.exposing {
                    ExposingInfo::All => true,
                    ExposingInfo::Explicit(items) => items.iter().any(|item| item.ends_with(')')),
                }
        })
    }

    /// Import quick-fixes for the name at `position` in `uri`, only when nothing
    /// in the file already brings that name into scope (local bindings, own
    /// declarations, explicit imports, or Elm default imports).
    pub fn import_fixes(&self, uri: &Url, position: Position) -> Vec<CodeFix> {
        if is_evergreen(uri) {
            return Vec::new();
        }
        let Some((tree, source)) = self.parse_uri(uri.as_str()) else {
            return Vec::new();
        };
        let tree = tree.as_ref();
        let source = source.as_ref();
        let node = node_at(tree.root_node(), to_point(position));
        let Some(written) = std::iter::successors(Some(node), |n| n.parent())
            .find(|n| matches!(n.kind(), "value_qid" | "upper_case_qid"))
        else {
            return Vec::new();
        };
        if std::iter::successors(Some(written), |n| n.parent())
            .any(|n| matches!(n.kind(), "module_declaration" | "import_clause"))
        {
            return Vec::new();
        }
        let own_module = self.get_module_name_from_uri(uri);
        let scope = Scope::of(&self.parser, source, &own_module);
        let (Some(name), Some(scope)) = (occurrence_at(written, source), scope) else {
            return Vec::new();
        };
        let is_local = name.namespace == Namespace::Value
            && name.qualifier.is_none()
            && binding_of(written, source, name.name).is_some();
        if is_local {
            return Vec::new();
        }
        let suppliers = self.suppliers(&name, &scope);
        suppliers
            .unwrap_or_default()
            .into_iter()
            .filter_map(|supplier| {
                let title = match supplier.exposing.items() {
                    [] => format!("Import {}", supplier.written()),
                    items => format!("Import {} from {}", items.join(", "), supplier.module),
                };
                let edits = in_lines(source, import_edits(tree, source, [supplier])).ok()?;
                Some(CodeFix { title, edits })
            })
            .collect()
    }

    /// Expose quick-fixes when `position` is on a declaration not yet listed in
    /// the module's explicit `exposing (...)` list.
    pub fn expose_fixes(&self, uri: &Url, position: Position) -> Vec<CodeFix> {
        let Some(module) = uri
            .to_file_path()
            .ok()
            .and_then(|path| self.find_module_by_path(&path))
        else {
            return Vec::new();
        };
        let ExposingInfo::Explicit(exposed) = &module.exposing else {
            return Vec::new();
        };
        let Some((tree, source)) = self.parse_uri(uri.as_str()) else {
            return Vec::new();
        };
        let Some(symbol) = module
            .symbols
            .iter()
            .find(|sym| position_in_range(position, sym.definition_range))
        else {
            return Vec::new();
        };
        let name = symbol.name.as_str();
        let already_exposed = exposed.iter().any(|item| {
            let trimmed = item.trim();
            trimmed == name || trimmed.strip_suffix("(..)").map(str::trim) == Some(name)
        });
        if already_exposed {
            return Vec::new();
        }
        let items = match symbol.kind {
            SymbolKind::Function | SymbolKind::Port | SymbolKind::Alias => {
                vec![name.to_string()]
            }
            SymbolKind::Type => vec![name.to_string(), format!("{}(..)", name)],
        };
        items
            .into_iter()
            .filter_map(|item| {
                let title = format!("Expose {item}");
                let edits = exposing_edits(&tree, &source, &[item], &[]).ok()?;
                let edits = in_lines(&source, edits).ok()?;
                Some(CodeFix { title, edits })
            })
            .collect()
    }

    /// Whether any import in `imports` brings `name` in `namespace` into scope unqualified.
    fn imports_bring(&self, imports: &[&ImportInfo], name: &str, namespace: Namespace) -> bool {
        imports.iter().any(|import| match &import.exposing {
            ExposingInfo::All => self.module_exposes_name(&import.module_name, namespace, name),
            ExposingInfo::Explicit(items) => {
                self.exposing_list_includes(items, &import.module_name, namespace, name)
            }
        })
    }

    /// Project modules (sorted) then package modules (sorted) other than `own`
    /// that declare and expose `name` in `namespace`, paired with the exposing item
    /// needed to import it (`Type(..)` for a custom-type variant).
    fn providers(&self, name: &str, namespace: Namespace, own: &str) -> Vec<(String, String)> {
        let mut project: BTreeMap<String, String> = BTreeMap::new();

        // Check project modules
        for (mod_name, module) in &self.modules {
            if mod_name == own {
                continue;
            }
            let Ok(uri) = Url::from_file_path(&module.path) else {
                continue;
            };
            if is_evergreen(&uri) {
                continue;
            }
            if let Some(item) = self.exposed_item_in_module(mod_name, namespace, name) {
                project.insert(mod_name.clone(), item);
            }
        }

        let packages = self.packages().importable(namespace, name).into_iter();
        let others: Vec<(String, String)> = packages
            .filter(|(module, _)| *module != own && !project.contains_key(*module))
            .map(|(module, item)| (module.to_string(), item))
            .collect();
        project.into_iter().chain(others).collect()
    }

    /// If project module `module_name` declares and exposes `name` in `namespace`,
    /// return the exposing list item (`name` or `Type(..)` for a custom-type variant).
    fn exposed_item_in_module(
        &self,
        module_name: &str,
        namespace: Namespace,
        name: &str,
    ) -> Option<String> {
        let module = self.modules.get(module_name)?;
        if !module.declares(namespace, name) {
            return None;
        }
        let item = match namespace {
            Namespace::Value | Namespace::Type => name.to_string(),
            Namespace::Constructor => match module.type_of_variant(name) {
                Some(parent_type) => format!("{}(..)", parent_type),
                None => name.to_string(),
            },
        };
        let is_exposed = match &module.exposing {
            ExposingInfo::All => true,
            ExposingInfo::Explicit(listed) => listed.iter().any(|entry| {
                let entry = entry.trim();
                if let Some(parent) = item.strip_suffix("(..)") {
                    entry == item || entry.strip_suffix("(..)").map(str::trim) == Some(parent)
                } else {
                    entry == item
                        || entry.strip_suffix("(..)").map(str::trim) == Some(item.as_str())
                }
            }),
        };
        is_exposed.then_some(item)
    }
}

/// A name in the code, from the node with its qualifier
fn occurrence_at<'s>(written: Node<'s>, source: &'s str) -> Option<Occurrence<'s>> {
    let (qualifier, name) = split_qid(written, source)?;
    Some(Occurrence {
        namespace: namespace_of(written),
        qualifier,
        name: &source[name.byte_range()],
        range: range_of(name),
        site: Site::Use,
    })
}

/// The qualifier in front of a name, with its dot
fn range_of_qualifier(name: &Occurrence) -> Range {
    let Position { line, character } = name.range.start;
    let length = name.qualifier.map_or(0, |qualifier| qualifier.len() + 1);
    Range::new(
        Position::new(line, character - length as u32),
        Position::new(line, character),
    )
}

fn namespace_of(written: Node) -> Namespace {
    if written.kind() == "value_qid" {
        return Namespace::Value;
    }
    let in_type = std::iter::successors(written.parent(), |n| n.parent()).any(|n| {
        matches!(
            n.kind(),
            "type_ref"
                | "type_expression"
                | "type_annotation"
                | "type_alias_declaration"
                | "union_variant"
                | "field_type"
                | "record_type"
                | "tuple_type"
        )
    });
    if in_type {
        Namespace::Type
    } else {
        Namespace::Constructor
    }
}

fn position_in_range(pos: Position, range: Range) -> bool {
    (pos.line > range.start.line
        || (pos.line == range.start.line && pos.character >= range.start.character))
        && (pos.line < range.end.line
            || (pos.line == range.end.line && pos.character <= range.end.character))
}

fn is_evergreen(uri: &Url) -> bool {
    super::is_evergreen(Path::new(uri.path()))
}

/// Whether the code has this name with no qualifier in front
fn contains_bare(code: &str, name: &str) -> bool {
    code.match_indices(name).any(|(at, _)| {
        let is_joined = |c: char| c == '.' || is_ident_char(c);
        !code[..at].ends_with(is_joined) && !code[at + name.len()..].starts_with(is_ident_char)
    })
}

#[cfg(test)]
mod tests {
    use super::super::packages::tests::{package, SHELF};
    use super::super::packages::PackageIndex;
    use super::super::test_support::{project, uri_of};
    use super::*;
    use crate::text::changes::with_edits;
    use std::fs;

    #[test]
    fn a_module_has_to_expose_what_others_name_of_its_new_code() {
        let shape = "module Data.Shape exposing (area)\n\n\ntype Shape\n    = Square\n    | Round\n\n\ntype alias Side =\n    Int\n\n\narea =\n    1\n\n\nscale =\n    2\n\n\nrest =\n    3\n";
        let reader = |head: &str, code: &str| {
            format!("module Reader exposing (..)\n\n{head}\n\n\nx =\n    {code}\n")
        };
        for (head, code, expected) in [
            // By its alias, by its name and by the last part of that, where it is still to be imported
            (
                "import Data.Shape as S",
                "( S.Round, S.scale, S.area )",
                &["Shape(..)", "scale"][..],
            ),
            ("import Data.Shape", "Data.Shape.Round", &["Shape(..)"]),
            ("import Html", "Shape.scale + Html.rest", &["scale"]),
            // In the import, and as an open one brings it
            (
                "import Data.Shape exposing (Shape(..), Side)",
                "1",
                &["Shape(..)", "Side"],
            ),
            ("import Data.Shape exposing (Shape)", "1", &["Shape"]),
            ("import Data.Shape exposing (..)", "rest", &["rest"]),
            (
                "import Data.Shape exposing (..)",
                "Html.rest Round",
                &["Shape(..)"],
            ),
            // The same words of something else
            (
                "import Html as Shape\nimport Data.Shape as S",
                "Shape.scale + scale + AS.rest",
                &[],
            ),
        ] {
            let reader = reader(head, code);
            let (dir, workspace) = project(&[("Data/Shape.elm", shape), ("Reader.elm", &reader)]);
            let new = ["Shape", "Side", "area", "scale", "rest"].map(str::to_string);
            let [uri, reader] = ["Data/Shape.elm", "Reader.elm"].map(|file| uri_of(&dir, file));
            assert_eq!(
                workspace.unexposed(&uri, &new, &[reader]),
                expected,
                "{head} {code}"
            );
        }
    }

    #[test]
    fn a_module_that_names_itself_as_others_do_is_told_where() {
        const LEASE: &str = "module Data.Lease exposing (..)

import Money


type Id
    = Id Int


first : Id
first =
    Id 0
";
        const USE: &str = "module Use exposing (..)

import Data.Lease as Lease


id =
    Lease.first
";
        let files = [("Data/Lease.elm", LEASE), ("Use.elm", USE)];
        let (dir, workspace) = project(&files);
        let uri = uri_of(&dir, "Data/Lease.elm");
        let own_in = |code: &str| {
            let after = LEASE.replace("Id 0", code);
            let names = workspace.unknown_names(&uri, &after, Some(LEASE));
            assert!(names.missing.is_empty(), "{:?}", names.missing);
            let line = after.lines().nth(11).unwrap();
            let own = names.own.iter();
            own.map(|range| {
                let (start, end) = (range.start.character, range.end.character);
                line[start as usize..end as usize].to_string()
            })
            .collect::<Vec<String>>()
        };
        assert_eq!(own_in("Data.Lease.Id 1"), ["Data.Lease."]);
        assert_eq!(own_in("max (Lease.Id 1) Lease.first"), ["Lease.", "Lease."]);
        // An import of that name is what it says
        assert_eq!(own_in("Money.first"), Vec::<String>::new());
    }

    #[test]
    fn a_constructor_is_missing_beside_the_opened_type_of_a_package() {
        let data = "module Data exposing (Id(..), Kind(..))\n\n\ntype Id\n    = Id Int\n\n\ntype Kind\n    = New\n";
        let use_it = |code: &str| {
            format!("module Use exposing (..)\n\nimport Data exposing (Id)\nimport Shelf exposing (Book(..))\n\n\nit =\n    {code}\n")
        };
        let (dir, workspace) = project(&[("Data.elm", data), ("Use.elm", &use_it("1"))]);
        let shelf = package(&dir, "shelf", r#"["Shelf"]"#, &[("Shelf.elm", SHELF)]);
        let index = PackageIndex::read(&workspace.parser, &[shelf]);
        assert!(workspace.packages.set(index).is_ok());
        let uri = uri_of(&dir, "Use.elm");
        let missing = |code: &str| {
            let found = workspace.unknown_names(&uri, &use_it(code), None).missing;
            let named = found
                .into_iter()
                .map(|one| (one.name, one.imports.join(" | ")));
            named.collect::<Vec<_>>()
        };
        let one = |name: &str, import: &str| vec![(name.to_string(), import.to_string())];
        assert_eq!(missing("New"), one("New", "Data exposing (Kind(..))"));
        // The import has the type, and the variant of the same name comes only with `(..)`
        assert_eq!(missing("Id 1"), one("Id", "Data exposing (Id(..))"));
        assert_eq!(missing("Essay 1"), []);
        assert_eq!(missing("Size 1"), one("Size", "Shelf exposing (Size)"));
        assert_eq!(missing("Closed 1"), one("Closed", ""));
    }

    #[test]
    fn import_fixes_handle_variants_core_defaults_locals_and_qualified_aliases() {
        let (temp_dir, mut workspace) = project(&[]);
        let src = temp_dir.path().join("src");
        fs::create_dir_all(src.join("Data")).unwrap();
        fs::write(
            src.join("Shapes.elm"),
            "module Shapes exposing (Shape(..), area, by, radius)\n\n\ntype Shape\n    = Circle Float\n    | Square Float\n\n\narea : Shape -> Float\narea shape =\n    0\n\n\nby : Float\nby =\n    1\n\n\nradius : Float\nradius =\n    1\n",
        )
        .unwrap();
        fs::write(
            src.join("Data/Helper.elm"),
            "module Data.Helper exposing (calc)\n\n\ncalc : Int -> Int\ncalc x =\n    x + 1\n",
        )
        .unwrap();
        fs::write(
            src.join("Use.elm"),
            concat!(
                "module Use exposing (total)\n",
                "\n",
                "import Shapes exposing (area)\n",
                "\n",
                "\n",
                "total : Float\n",
                "total =\n",
                "    area (Circle (identity 1))\n",
                "\n",
                "\n",
                "scaled : { by : Float } -> ( Float, Float ) -> Float\n",
                "scaled { by } ( radius, other ) =\n",
                "    by * radius * other\n",
                "\n",
                "\n",
                "extra : Int\n",
                "extra =\n",
                "    Helper.calc 1\n",
            ),
        )
        .unwrap();
        workspace.initialize().unwrap();
        let uri = Url::from_file_path(src.join("Use.elm")).unwrap();

        // Missing variant `Circle` offers `Import Shape(..) from Shapes` extending existing import
        let circle = workspace.import_fixes(&uri, Position::new(7, 10));
        assert_eq!(circle.len(), 1);
        assert_eq!(circle[0].title, "Import Shape(..) from Shapes");
        assert_eq!(circle[0].edits[0].new_text, ", Shape(..)");

        // Core default `identity` offers no import
        assert_eq!(workspace.import_fixes(&uri, Position::new(7, 18)), vec![]);

        // Already imported `area` offers no import
        assert_eq!(workspace.import_fixes(&uri, Position::new(7, 5)), vec![]);

        // Local params `{ by }`, `radius` offer no import
        assert_eq!(workspace.import_fixes(&uri, Position::new(12, 4)), vec![]);
        assert_eq!(workspace.import_fixes(&uri, Position::new(12, 10)), vec![]);

        // Qualified `Helper.calc` offers `Import Data.Helper as Helper`
        let qualified = workspace.import_fixes(&uri, Position::new(17, 12));
        assert_eq!(qualified.len(), 1);
        assert_eq!(qualified[0].title, "Import Data.Helper as Helper");
        assert_eq!(
            qualified[0].edits[0].new_text,
            "\nimport Data.Helper as Helper"
        );

        // Unexposed declaration `extra` offers `Expose extra` with real edit
        let expose = workspace.expose_fixes(&uri, Position::new(16, 1));
        assert_eq!(expose.len(), 1);
        assert_eq!(expose[0].title, "Expose extra");
        assert_eq!(expose[0].edits[0].new_text, ", extra");

        // Already exposed `total` offers nothing
        assert_eq!(workspace.expose_fixes(&uri, Position::new(6, 1)), vec![]);
    }

    #[test]
    fn a_variant_opens_the_type_that_the_import_has() {
        let shapes = "module Shapes exposing (Shape(..), area)\n\n\ntype Shape\n    = Circle\n\n\narea =\n    0\n";
        let user = "module Use exposing (it)\n\nimport Shapes exposing (Shape, area)\n\n\nit =\n    Circle\n";
        let (dir, workspace) = project(&[("Shapes.elm", shapes), ("Use.elm", user)]);
        let fixes = workspace.import_fixes(&uri_of(&dir, "Use.elm"), Position::new(6, 4));
        let [CodeFix { title, edits }] = &fixes[..] else {
            panic!("{fixes:?}");
        };
        assert_eq!(title, "Import Shape(..) from Shapes");
        assert_eq!(
            with_edits(user, edits),
            user.replace("(Shape, area)", "(Shape(..), area)")
        );
    }
}
