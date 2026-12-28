//! Where the names of a module lead: to a declaration of the project, or to one
//! of a package.

use lsp_types::{Position, Url};

use super::declarations::covers;
use super::defaults::{is_default_name, DEFAULT_IMPORTS};
use super::{ExposingInfo, GlobalSymbol, ImportInfo, Namespace, Workspace};
use crate::parser::to_point;

impl Workspace {
    /// The first symbol of this name, of the project before the packages
    pub fn find_definition(&self, name: &str) -> Option<&GlobalSymbol> {
        self.symbols
            .get(name)
            .next()
            .or_else(|| self.packages().definition(name))
    }

    /// The module or alias written before the name at `position` in the file
    /// at `uri`, such as `Other` in `Other.helper` or `Page.Home` in
    /// `Page.Home.Model`. `None` for a bare name or a position on the qualifier.
    pub fn qualifier_at(&self, uri: &Url, position: Position) -> Option<String> {
        let (tree, source) = self.parse_at(uri.as_str(), position)?;
        let point = to_point(position);
        let mut qid = tree.root_node().descendant_for_point_range(point, point)?;
        while !matches!(qid.kind(), "value_qid" | "upper_case_qid") {
            qid = qid.parent()?;
        }
        let name = qid.named_child(u32::try_from(qid.named_child_count().checked_sub(1)?).ok()?)?;
        if point < name.start_position() || point > name.end_position() {
            return None;
        }
        let written = source.get(qid.start_byte()..name.start_byte())?;
        let qualifier = written.trim_end_matches('.');
        (!qualifier.is_empty()).then(|| qualifier.to_string())
    }

    /// The symbol `name` declared by `module_name`, checking project symbols before packages.
    pub(crate) fn definition_in_module(
        &self,
        module_name: &str,
        name: &str,
    ) -> Option<&GlobalSymbol> {
        if let Some(sym) = self
            .symbols
            .get(name)
            .find(|s| s.module_name == module_name)
        {
            return Some(sym);
        }
        let qualified = format!("{}.{}", module_name, name);
        self.packages().definition(&qualified)
    }

    /// Whether `module_name` exposes `name` (used by `ExposingInfo::All` imports
    /// and scope-aware code actions).
    pub(crate) fn module_exposes_name(
        &self,
        module_name: &str,
        namespace: Namespace,
        name: &str,
    ) -> bool {
        if let Some(module) = self.modules.get(module_name) {
            if !module.declares(namespace, name) {
                return false;
            }
            return match &module.exposing {
                ExposingInfo::All => true,
                ExposingInfo::Explicit(items) => {
                    self.exposing_list_includes(items, module_name, namespace, name)
                }
            };
        }
        let module = self.packages().module(module_name);
        module.is_some_and(|module| module.exposes(namespace, name))
    }

    /// Whether an explicit `exposing (...)` item list exposes `name` of `module_name`.
    pub(crate) fn exposing_list_includes(
        &self,
        items: &[String],
        module_name: &str,
        namespace: Namespace,
        name: &str,
    ) -> bool {
        let is_listed = |entry: &str| items.iter().any(|item| covers(item.trim(), entry));
        if namespace != Namespace::Constructor {
            return is_listed(name);
        }
        // A variant comes where its type is opened, and the constructor of a record with the alias
        let is_listed_with = |of_type: Option<&str>| match of_type {
            Some(of_type) => is_listed(&format!("{of_type}(..)")),
            None => is_listed(name),
        };
        if let Some(module) = self.modules.get(module_name) {
            return module.declares(namespace, name)
                && is_listed_with(module.type_of_variant(name));
        }
        if let Some(module) = self.packages().module(module_name) {
            return module.is_in(items, namespace, name);
        }
        is_listed_with(match (module_name, name) {
            ("Maybe", "Just" | "Nothing") => Some("Maybe"),
            ("Result", "Ok" | "Err") => Some("Result"),
            ("Basics", "True" | "False") => Some("Bool"),
            ("Basics", "LT" | "EQ" | "GT") => Some("Order"),
            _ => None,
        })
    }

    /// The definition that `name` means in the file at `uri`, respecting `qualifier`
    /// (module name or import alias), the file's own declarations, explicit imports,
    /// and Elm's implicit default imports (`Basics`, `Maybe`, `Result`, `Cmd`, `Sub`, ...).
    pub fn find_definition_from(
        &self,
        uri: &Url,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<&GlobalSymbol> {
        let current = uri
            .to_file_path()
            .ok()
            .and_then(|path| self.find_module_by_path(&path));
        let imports: Vec<&ImportInfo> = current
            .map(|m| m.imports.as_slice())
            .unwrap_or(&[])
            .iter()
            .chain(DEFAULT_IMPORTS.iter())
            .collect();

        if let Some(qualifier) = qualifier {
            let matching: Vec<&str> = imports
                .iter()
                .filter(|import| import.qualifier() == qualifier)
                .map(|imp| imp.module_name.as_str())
                .collect();
            for module in &matching {
                if let Some(sym) = self.definition_in_module(module, name) {
                    return Some(sym);
                }
            }
            if matching.is_empty() {
                return self.definition_in_module(qualifier, name);
            }
            return None;
        }

        let namespaces: &[Namespace] = if name.starts_with(char::is_uppercase) {
            &[Namespace::Type, Namespace::Constructor]
        } else {
            &[Namespace::Value]
        };

        if let Some(module) = current {
            if let Some(sym) = self.definition_in_module(&module.module_name, name) {
                return Some(sym);
            }
            for import in &imports {
                if let ExposingInfo::Explicit(exposed) = &import.exposing {
                    if namespaces.iter().any(|&ns| {
                        self.exposing_list_includes(exposed, &import.module_name, ns, name)
                    }) {
                        if let Some(sym) = self.definition_in_module(&import.module_name, name) {
                            return Some(sym);
                        }
                    }
                }
            }
            for import in &imports {
                if matches!(import.exposing, ExposingInfo::All)
                    && namespaces
                        .iter()
                        .any(|&ns| self.module_exposes_name(&import.module_name, ns, name))
                {
                    if let Some(sym) = self.definition_in_module(&import.module_name, name) {
                        return Some(sym);
                    }
                }
            }
            return None;
        }

        if namespaces.iter().any(|&ns| is_default_name(ns, name)) {
            return None;
        }
        self.find_definition(name)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{project, uri_of};
    use super::*;

    #[test]
    fn test_find_definition_from_respects_qualifier_alias_exposing_and_own_module() {
        let aaa = "module Aaa exposing (helper)\n\n\nhelper : String\nhelper =\n    \"aaa\"\n";
        let other =
            "module Other exposing (helper)\n\n\nhelper : String\nhelper =\n    \"other\"\n";
        let exposed = "module Exposed exposing (greet)\n\n\ngreet : String\ngreet =\n    \"hi\"\n";
        let main = "module Main exposing (main)\n\nimport Exposed exposing (greet)\nimport Other as O\n\n\nhelper : String\nhelper =\n    \"own\"\n\n\nmain : String\nmain =\n    O.helper ++ helper ++ greet\n";
        let (dir, workspace) = project(&[
            ("Aaa.elm", aaa),
            ("Other.elm", other),
            ("Exposed.elm", exposed),
            ("Main.elm", main),
        ]);
        let main_uri = uri_of(&dir, "Main.elm");

        let q = workspace.qualifier_at(&main_uri, Position::new(13, 6));
        assert_eq!(q.as_deref(), Some("O"));
        let aliased = workspace
            .find_definition_from(&main_uri, q.as_deref(), "helper")
            .unwrap();
        assert_eq!(aliased.module_name, "Other");

        let own = workspace
            .find_definition_from(&main_uri, None, "helper")
            .unwrap();
        assert_eq!(own.module_name, "Main");

        let imp = workspace
            .find_definition_from(&main_uri, None, "greet")
            .unwrap();
        assert_eq!(imp.module_name, "Exposed");

        assert!(workspace
            .find_definition_from(&main_uri, Some("Missing"), "helper")
            .is_none());

        // A bare core default (`identity`) does not fall back to an unrelated project module,
        // and an `exposing (..)` import skips unexposed private helpers.
        let unimported =
            "module Unimported exposing (identity)\n\n\nidentity : a -> a\nidentity x =\n    x\n";
        let inner = "module Inner exposing (publicFn)\n\n\npublicFn : Int\npublicFn =\n    1\n\n\nstep : Int\nstep =\n    2\n";
        let outer = "module Outer exposing (step)\n\n\nstep : Int\nstep =\n    3\n";
        let consumer = "module Consumer exposing (x)\n\nimport Inner exposing (..)\nimport Outer exposing (..)\n\n\nx : Int\nx =\n    identity step\n";
        let (dir2, ws2) = project(&[
            ("Unimported.elm", unimported),
            ("Inner.elm", inner),
            ("Outer.elm", outer),
            ("Consumer.elm", consumer),
        ]);
        let consumer_uri = uri_of(&dir2, "Consumer.elm");
        // Bare `identity` never jumps to unimported `Unimported.identity`
        assert!(ws2
            .find_definition_from(&consumer_uri, None, "identity")
            .is_none_or(|sym| sym.module_name == "Basics"));
        // Bare `step` resolves to `Outer` (which exposes `step`), not `Inner` (where `step` is private)
        let step = ws2
            .find_definition_from(&consumer_uri, None, "step")
            .expect("step from Outer");
        assert_eq!(step.module_name, "Outer");
    }
}
