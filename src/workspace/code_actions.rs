//! The code actions of a place in a file: the imports that would bring a
//! name that nothing in the file brings, and the exposing of a declaration
//! that its module does not expose.

use std::collections::{BTreeMap, HashMap};

use tower_lsp::lsp_types::{Position, Range, SymbolKind, TextEdit, Url};
use tree_sitter::{Node, Point, Tree};

use super::used_imports::{listed, qualifies, use_of, Role};
use super::variant_operations::writes_record;
use super::{ExposingInfo, Workspace};
use crate::binder::BoundSymbolKind;
use crate::module_header;

/// A change to one file that a code action makes
#[derive(Debug, PartialEq)]
pub struct CodeFix {
    pub title: String,
    pub edit: TextEdit,
}

impl Workspace {
    /// The imports that would bring the name written at `position` of the
    /// file at `uri`, where nothing in the file brings it: no binding around
    /// it, no declaration of the file, no import, nor what every module
    /// imports. A bare name comes from a module that exposes it, by its import
    /// or by a new one; `Q.name` from a module called `Q`, or whose name ends
    /// in `.Q`, by a new import under that alias. None in an Evergreen
    /// migration, nor from one.
    pub fn import_fixes(&self, uri: &Url, position: Position) -> Vec<CodeFix> {
        let (Some(tree), Some(source)) = (
            self.type_checker.get_tree(uri.as_str()),
            self.type_checker.get_source(uri.as_str()),
        ) else {
            return Vec::new();
        };
        let point = Point::new(position.line as usize, position.character as usize);
        let node = node_at(tree.root_node(), point);
        let mut ancestors = std::iter::successors(Some(node), |node| node.parent());
        let Some(written) =
            ancestors.find(|node| matches!(node.kind(), "value_qid" | "upper_case_qid"))
        else {
            return Vec::new();
        };
        if ancestors.any(|node| matches!(node.kind(), "module_declaration" | "import_clause"))
            || is_evergreen(uri)
        {
            return Vec::new();
        }
        let Some(used) = use_of(written, source) else {
            return Vec::new();
        };
        let own = module_header::module_name(tree, source).unwrap_or_default();
        let imports: Vec<_> = module_header::imports(tree, source)
            .into_iter()
            .chain(module_header::default_imports())
            .collect();

        match used.qualifier {
            Some((qualifier, _)) => {
                if imports.iter().any(|import| qualifies(import, &qualifier)) {
                    return Vec::new();
                }
                let suffix = format!(".{}", qualifier);
                self.providers(&used.name, used.role, &own)
                    .into_iter()
                    .map(|(module, _)| module)
                    .filter(|module| *module == qualifier || module.ends_with(&suffix))
                    .filter(|module| !imports.iter().any(|import| import.module_name == *module))
                    .map(|module| {
                        let import = if module == qualifier {
                            module
                        } else {
                            format!("{} as {}", module, qualifier)
                        };
                        CodeFix {
                            title: format!("Import {}", import),
                            edit: new_import(tree, source, &format!("import {}", import)),
                        }
                    })
                    .collect()
            }
            None => {
                if binds(tree, source, written, &used.name)
                    || self.brings(&imports, &used.name, used.role)
                {
                    return Vec::new();
                }
                self.providers(&used.name, used.role, &own)
                    .into_iter()
                    .map(|(module, item)| {
                        let edit =
                            extended_import(tree, source, &module, &item).unwrap_or_else(|| {
                                new_import(
                                    tree,
                                    source,
                                    &format!("import {} exposing ({})", module, item),
                                )
                            });
                        CodeFix {
                            title: format!("Import {} from {}", item, module),
                            edit,
                        }
                    })
                    .collect()
            }
        }
    }

    /// The items to add to the exposing list of the module of the file at
    /// `uri` so that it exposes the declaration whose name is at `position`:
    /// the name of a function, a port or an alias, and a custom type with its
    /// variants or without them. None where the module exposes it already,
    /// or exposes everything.
    pub fn expose_fixes(&self, uri: &Url, position: Position) -> Vec<CodeFix> {
        let (Some(module), Some(tree)) = (
            self.get_module_at_uri(uri),
            self.type_checker.get_tree(uri.as_str()),
        ) else {
            return Vec::new();
        };
        let ExposingInfo::Explicit(_) = module.exposing else {
            return Vec::new();
        };
        let Some(symbol) = module
            .symbols
            .iter()
            .find(|symbol| symbol.is_position_on_name(position))
        else {
            return Vec::new();
        };
        let name = symbol.name.as_str();
        let items = match symbol.kind {
            SymbolKind::FUNCTION | SymbolKind::INTERFACE
                if !module.exposing.exposes_value(name) =>
            {
                vec![name.to_string()]
            }
            SymbolKind::STRUCT if !module.exposing.exposes_type(name) => vec![name.to_string()],
            SymbolKind::ENUM if !module.exposing.exposes_type(name) => {
                vec![name.to_string(), format!("{}(..)", name)]
            }
            _ => Vec::new(),
        };
        let root = tree.root_node();
        let mut cursor = root.walk();
        let declaration = root
            .children(&mut cursor)
            .find(|child| child.kind() == "module_declaration");
        let Some(list) =
            declaration.and_then(|declaration| child_of_kind(declaration, "exposing_list"))
        else {
            return Vec::new();
        };
        items
            .into_iter()
            .filter_map(|item| {
                Some(CodeFix {
                    title: format!("Expose {}", item),
                    edit: listed_in(list, &item)?,
                })
            })
            .collect()
    }

    /// Whether one of `imports` brings `name`, used as `role`, by a bare
    /// name, or may bring it: one that exposes everything of a module that
    /// the index does not know
    fn brings(&self, imports: &[module_header::ImportInfo], name: &str, role: Role) -> bool {
        imports.iter().any(|import| {
            let module = import.module_name.as_str();
            let declarations = || self.declarations_of(module);
            match &import.exposing {
                // What the module declares and exposes
                ExposingInfo::All => declarations().is_none_or(|declarations| {
                    declarations.item_for(name, role).is_some_and(|item| {
                        self.exposing_of(module)
                            .is_none_or(|exposing| exposes_item(&exposing, &item))
                    })
                }),
                // A list tells a value or a type by itself, and a variant with what declares it
                ExposingInfo::Explicit(items) => {
                    let declarations = (role == Role::Constructor).then(declarations).flatten();
                    !listed(items, name, role, declarations.as_ref()).is_empty()
                }
            }
        })
    }

    /// The modules other than `own` that declare `name` as `role` and expose
    /// it, each with the item of an exposing list that brings it: the
    /// project's, then the packages', each in the order of their names
    fn providers(&self, name: &str, role: Role, own: &str) -> Vec<(String, String)> {
        let mut found: BTreeMap<String, String> = BTreeMap::new();
        let mut packages: BTreeMap<String, String> = BTreeMap::new();
        let mut exposed: HashMap<String, Option<ExposingInfo>> = HashMap::new();
        let candidates = [&self.symbols, &self.external_symbols]
            .into_iter()
            .filter_map(|index| index.get(name))
            .flatten();
        for symbol in candidates {
            let fits = match role {
                Role::Value => matches!(symbol.kind, SymbolKind::FUNCTION | SymbolKind::INTERFACE),
                Role::Type => matches!(symbol.kind, SymbolKind::ENUM | SymbolKind::STRUCT),
                Role::Constructor => {
                    symbol.kind == SymbolKind::STRUCT
                        && symbol.signature.as_deref().is_some_and(writes_record)
                }
                Role::Operator => false,
            };
            let module = &symbol.module_name;
            if !fits || module == own || is_evergreen(&symbol.definition_uri) {
                continue;
            }
            let exposing = exposed
                .entry(module.clone())
                .or_insert_with(|| self.exposing_of(module));
            let is_exposed = exposing.as_ref().is_some_and(|exposing| match role {
                Role::Value => exposing.exposes_value(name),
                _ => exposing.exposes_type(name),
            });
            if is_exposed {
                let into = if self.modules.contains_key(module) {
                    &mut found
                } else {
                    &mut packages
                };
                into.insert(module.clone(), name.to_string());
            }
        }
        // A variant, which the index keeps with its type
        if role == Role::Constructor {
            for module in self.modules.values() {
                if module.module_name == own
                    || module.path.to_string_lossy().contains("/Evergreen/")
                {
                    continue;
                }
                let open = module.symbols.iter().find(|symbol| {
                    symbol.kind == SymbolKind::ENUM
                        && symbol.variants.iter().any(|variant| variant.name == name)
                        && match &module.exposing {
                            ExposingInfo::All => true,
                            ExposingInfo::Explicit(items) => {
                                items.contains(&format!("{}(..)", symbol.name))
                            }
                        }
                });
                if let Some(declared) = open {
                    found.insert(module.module_name.clone(), format!("{}(..)", declared.name));
                }
            }
        }
        let packages: Vec<_> = packages
            .into_iter()
            .filter(|(module, _)| !found.contains_key(module))
            .collect();
        found.into_iter().chain(packages).collect()
    }

    /// What the module named `module` exposes: one of the project's, or one
    /// of a package's
    fn exposing_of(&self, module: &str) -> Option<ExposingInfo> {
        if let Some(found) = self.modules.get(module) {
            return Some(found.exposing.clone());
        }
        let source = std::fs::read_to_string(self.external_modules.get(module)?).ok()?;
        let tree = self.parser.parse(&source)?;
        Some(module_header::exposing(&tree, &source))
    }
}

/// Whether `exposing` has the item `item` of an exposing list: a value, a
/// type, or a type with its variants
fn exposes_item(exposing: &ExposingInfo, item: &str) -> bool {
    match (exposing, item.strip_suffix("(..)")) {
        (ExposingInfo::All, _) => true,
        (ExposingInfo::Explicit(items), Some(_)) => items.iter().any(|listed| listed == item),
        (_, None) if item.starts_with(|c: char| c.is_uppercase()) => exposing.exposes_type(item),
        (_, None) => exposing.exposes_value(item),
    }
}

/// The smallest node at `point`: the one that starts there, rather than the
/// one that ends there, as `(` ends where `Circle` starts in `(Circle 1)`
fn node_at(root: Node, point: Point) -> Node {
    let mut node = root;
    loop {
        let mut cursor = node.walk();
        let children: Vec<Node> = node.children(&mut cursor).collect();
        let within = children
            .iter()
            .find(|child| child.start_position() <= point && point < child.end_position())
            .or_else(|| children.iter().find(|child| child.end_position() == point));
        match within {
            Some(child) => node = *child,
            None => return node,
        }
    }
}

/// Whether the file at `uri` is an Evergreen migration, a snapshot of the past
fn is_evergreen(uri: &Url) -> bool {
    uri.path().contains("/Evergreen/")
}

/// Whether the file binds `name` around `node`: a declaration of its own, a
/// parameter, a name of a pattern or a function of a `let`. Not the name of
/// a module or the alias of one, which `import AgencyCalendar as Calendar`
/// binds and which is no type nor value.
fn binds(tree: &Tree, source: &str, node: Node, name: &str) -> bool {
    let links = crate::binder::bind_tree(source, tree);
    std::iter::successors(Some(node), |node| node.parent()).any(|around| {
        let bound = links
            .get_all_symbols(around.id(), name)
            .iter()
            .any(|symbol| symbol.kind != BoundSymbolKind::Import);
        // The binder leaves out the parameters of a function
        let parameter = around.kind() == "value_declaration"
            && around
                .child_by_field_name("functionDeclarationLeft")
                .is_some_and(|left| {
                    let mut cursor = left.walk();
                    let parameters: Vec<Node> = left.named_children(&mut cursor).skip(1).collect();
                    parameters
                        .into_iter()
                        .any(|parameter| pattern_binds(parameter, source, name))
                });
        bound || parameter
    })
}

/// Whether the pattern `pattern` binds `name`
fn pattern_binds(pattern: Node, source: &str, name: &str) -> bool {
    let binding = pattern.kind() == "lower_pattern"
        || (pattern.kind() == "lower_case_identifier"
            && pattern
                .parent()
                .is_some_and(|parent| parent.kind() == "record_pattern"));
    if binding {
        return &source[pattern.byte_range()] == name;
    }
    let mut cursor = pattern.walk();
    let children: Vec<Node> = pattern.children(&mut cursor).collect();
    children
        .into_iter()
        .any(|child| pattern_binds(child, source, name))
}

/// The edit that adds `item` to the import of `module` that the file writes
/// first, if it writes one that does not expose everything
fn extended_import(tree: &Tree, source: &str, module: &str, item: &str) -> Option<TextEdit> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let import = root.children(&mut cursor).find(|child| {
        child.kind() == "import_clause"
            && child_of_kind(*child, "upper_case_qid")
                .is_some_and(|name| &source[name.byte_range()] == module)
    })?;
    match child_of_kind(import, "exposing_list") {
        Some(list) => listed_in(list, item),
        None => Some(inserted(
            import.end_position(),
            format!(" exposing ({})", item),
        )),
    }
}

/// The edit that adds `item` after the last item of the exposing list
/// `list`, none where the list exposes everything
fn listed_in(list: Node, item: &str) -> Option<TextEdit> {
    let mut cursor = list.walk();
    let last = list
        .children(&mut cursor)
        .filter(|child| child.kind().starts_with("exposed_") || child.kind() == "double_dot")
        .last()?;
    (last.kind() != "double_dot").then(|| inserted(last.end_position(), format!(", {}", item)))
}

/// The edit that writes the import `line` after the last import of the
/// file, or else after its module declaration and the documentation of it
fn new_import(tree: &Tree, source: &str, line: &str) -> TextEdit {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let children: Vec<Node> = root.children(&mut cursor).collect();
    if let Some(last) = children
        .iter()
        .rev()
        .find(|child| child.kind() == "import_clause")
    {
        return inserted(last.end_position(), format!("\n{}", line));
    }
    let header = children
        .iter()
        .position(|child| child.kind() == "module_declaration");
    match header {
        Some(at) => {
            let documented = children.get(at + 1).filter(|next| {
                next.kind() == "block_comment" && source[next.byte_range()].starts_with("{-|")
            });
            let end = documented.unwrap_or(&children[at]).end_position();
            inserted(end, format!("\n\n{}", line))
        }
        None => inserted(Point::new(0, 0), format!("{}\n\n", line)),
    }
}

fn inserted(at: Point, text: String) -> TextEdit {
    let at = Position::new(at.row as u32, at.column as u32);
    TextEdit {
        range: Range::new(at, at),
        new_text: text,
    }
}

fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .find(|child| child.kind() == kind);
    found
}

#[cfg(test)]
mod tests {
    use super::super::tests::create_test_workspace;
    use super::*;
    use std::fs;

    #[test]
    fn test_a_variant_comes_with_its_type_and_the_core_brings_its_own() {
        let (temp_dir, mut workspace) = create_test_workspace();
        let src = temp_dir.path().join("src");
        fs::write(
            src.join("Shapes.elm"),
            "module Shapes exposing (Shape(..), area, by, radius)\n\n\ntype Shape\n    = Circle Float\n    | Square Float\n\n\narea : Shape -> Float\narea shape =\n    0\n\n\nby : Float\nby =\n    1\n\n\nradius : Float\nradius =\n    1\n",
        )
        .unwrap();
        fs::write(
            src.join("Use.elm"),
            "module Use exposing (total)\n\nimport Shapes exposing (area)\n\n\ntotal : Float\ntotal =\n    area (Circle (identity 1))\n\n\nscaled : { by : Float } -> ( Float, Float ) -> Float\nscaled { by } ( radius, other ) =\n    by * radius * other\n\n\nhalf : Float -> Float\nhalf radius =\n    radius / 2\n",
        )
        .unwrap();
        workspace.initialize().unwrap();
        let uri = Url::from_file_path(src.join("Use.elm")).unwrap();
        let titles = |character| {
            workspace
                .import_fixes(&uri, Position::new(7, character))
                .into_iter()
                .map(|fix| fix.title)
                .collect::<Vec<_>>()
        };
        assert_eq!(titles(10), ["Import Shape(..) from Shapes"]);
        // Without the core in the index, `identity` comes with Basics all the same
        assert_eq!(titles(18), Vec::<String>::new());
        // Nor does a parameter, in a pattern or not
        for (line, character) in [(12, 4), (12, 9), (17, 4)] {
            let parameters = workspace.import_fixes(&uri, Position::new(line, character));
            assert_eq!(parameters, Vec::new(), "at {}:{}", line, character);
        }
    }
}
