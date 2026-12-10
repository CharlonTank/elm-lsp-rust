//! Scope-aware code actions: missing imports (bare and qualified) and exposing
//! module declarations.

use std::collections::BTreeMap;
use tower_lsp::lsp_types::{Position, Range, SymbolKind, TextEdit, Url};
use tree_sitter::{Node, Point, Tree};

use super::bindings::{binding_of, node_at};
use super::resolve::{split_qid, Declared, Namespace};
use super::{default_import_infos, is_core_default_name, ExposingInfo, ImportInfo, Workspace};
use crate::parser::child_of_kind;

/// A single-file code action edit produced by `import_fixes` or `expose_fixes`.
#[derive(Debug, PartialEq)]
pub struct CodeFix {
    pub title: String,
    pub edit: TextEdit,
}

impl Workspace {
    /// Import quick-fixes for the name at `position` in `uri`, only when nothing
    /// in the file already brings that name into scope (local bindings, own
    /// declarations, explicit imports, or Elm default imports).
    pub fn import_fixes(&self, uri: &Url, position: Position) -> Vec<CodeFix> {
        if is_evergreen(uri) {
            return Vec::new();
        }
        let Some((tree, source)) = self.parsed.get(uri.as_str()) else {
            return Vec::new();
        };
        let point = Point::new(position.line as usize, position.character as usize);
        let node = node_at(tree.root_node(), point);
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
        let Some((qualifier, name_node)) = split_qid(written, source) else {
            return Vec::new();
        };
        let name = &source[name_node.byte_range()];
        let namespace = namespace_of(written);

        let own_module = uri
            .to_file_path()
            .ok()
            .and_then(|path| self.find_module_by_path(&path));
        let own_name = own_module.map(|m| m.module_name.as_str()).unwrap_or("");
        let defaults = default_import_infos();
        let imports: Vec<&ImportInfo> = own_module
            .map(|m| m.imports.as_slice())
            .unwrap_or(&[])
            .iter()
            .chain(&defaults)
            .collect();

        match qualifier {
            Some(q) => {
                if imports.iter().any(|imp| qualifies(imp, q)) {
                    return Vec::new();
                }
                let suffix = format!(".{}", q);
                self.providers(name, namespace, own_name)
                    .into_iter()
                    .map(|(module, _)| module)
                    .filter(|module| module == q || module.ends_with(&suffix))
                    .filter(|module| !imports.iter().any(|imp| imp.module_name == *module))
                    .map(|module| {
                        let import_spec = if module == q {
                            module
                        } else {
                            format!("{} as {}", module, q)
                        };
                        CodeFix {
                            title: format!("Import {}", import_spec),
                            edit: new_import(tree, source, &format!("import {}", import_spec)),
                        }
                    })
                    .collect()
            }
            None => {
                if namespace == Namespace::Value && binding_of(written, source, name).is_some() {
                    return Vec::new();
                }
                let own_declared = Declared::of(tree.root_node(), source);
                if own_declared.has(namespace, name) {
                    return Vec::new();
                }
                if is_core_default_name(name, namespace)
                    || self.imports_bring(&imports, name, namespace)
                {
                    return Vec::new();
                }
                self.providers(name, namespace, own_name)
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
        let Some((tree, _)) = self.parsed.get(uri.as_str()) else {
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
            SymbolKind::FUNCTION | SymbolKind::INTERFACE | SymbolKind::STRUCT => {
                vec![name.to_string()]
            }
            SymbolKind::ENUM => vec![name.to_string(), format!("{}(..)", name)],
            _ => Vec::new(),
        };
        let Some(list) = child_of_kind(tree.root_node(), "module_declaration")
            .and_then(|decl| child_of_kind(decl, "exposing_list"))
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
        let mut packages: BTreeMap<String, String> = BTreeMap::new();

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

        // Check cached package modules (values & types)
        if namespace != Namespace::Constructor {
            if let Some(symbols) = self.external_symbols().get(name) {
                for sym in symbols {
                    if sym.module_name == own || project.contains_key(&sym.module_name) {
                        continue;
                    }
                    let fits = match namespace {
                        Namespace::Value => {
                            matches!(sym.kind, SymbolKind::FUNCTION | SymbolKind::INTERFACE)
                        }
                        Namespace::Type => {
                            matches!(sym.kind, SymbolKind::ENUM | SymbolKind::STRUCT)
                        }
                        Namespace::Constructor => false,
                    };
                    if fits {
                        packages
                            .entry(sym.module_name.clone())
                            .or_insert_with(|| name.to_string());
                    }
                }
            }
        }

        project.into_iter().chain(packages).collect()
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
        let uri = Url::from_file_path(&module.path).ok()?;
        let (tree, source) = self.parsed.get(uri.as_str())?;
        let declared = Declared::of(tree.root_node(), source);
        if !declared.has(namespace, name) {
            return None;
        }
        let item = match namespace {
            Namespace::Value | Namespace::Type => name.to_string(),
            Namespace::Constructor => {
                if declared.is_record_alias(name) {
                    name.to_string()
                } else {
                    let parent_type = declared.type_of_variant(name)?;
                    format!("{}(..)", parent_type)
                }
            }
        };
        let is_exposed = match &module.exposing {
            ExposingInfo::All => true,
            ExposingInfo::Explicit(listed) => listed.iter().any(|entry| {
                let entry = entry.trim();
                if let Some(parent) = item.strip_suffix("(..)") {
                    entry == item || entry.strip_suffix("(..)").map(str::trim) == Some(parent)
                } else {
                    entry == item || entry.strip_suffix("(..)").map(str::trim) == Some(item.as_str())
                }
            }),
        };
        is_exposed.then_some(item)
    }
}

fn qualifies(import: &ImportInfo, qualifier: &str) -> bool {
    match &import.alias {
        Some(alias) => alias == qualifier,
        None => import.module_name == qualifier,
    }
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
    uri.path().contains("/Evergreen/")
}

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

fn listed_in(list: Node, item: &str) -> Option<TextEdit> {
    let mut cursor = list.walk();
    let last = list
        .children(&mut cursor)
        .filter(|child| child.kind().starts_with("exposed_") || child.kind() == "double_dot")
        .last()?;
    (last.kind() != "double_dot").then(|| inserted(last.end_position(), format!(", {}", item)))
}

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
    match children
        .iter()
        .position(|child| child.kind() == "module_declaration")
    {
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
    let pos = Position::new(at.row as u32, at.column as u32);
    TextEdit {
        range: Range::new(pos, pos),
        new_text: text,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::create_test_workspace;
    use super::*;
    use std::fs;

    #[test]
    fn import_fixes_handle_variants_core_defaults_locals_and_qualified_aliases() {
        let (temp_dir, mut workspace) = create_test_workspace();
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
        assert_eq!(circle[0].edit.new_text, ", Shape(..)");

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
            qualified[0].edit.new_text,
            "\nimport Data.Helper as Helper"
        );

        // Unexposed declaration `extra` offers `Expose extra` with real edit
        let expose = workspace.expose_fixes(&uri, Position::new(16, 1));
        assert_eq!(expose.len(), 1);
        assert_eq!(expose[0].title, "Expose extra");
        assert_eq!(expose[0].edit.new_text, ", extra");

        // Already exposed `total` offers nothing
        assert_eq!(workspace.expose_fixes(&uri, Position::new(6, 1)), vec![]);
    }
}
