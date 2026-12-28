//! What the packages of the project declare, and what of it the project can
//! import. It is read from the sources that the compiler has downloaded.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use super::index::read_file;
use super::resolve::{exposed_in, Declared, Namespace};
use super::{ExposingInfo, GlobalSymbol};
use crate::parallel::in_parallel;
use crate::parser::ElmParser;

/// A package in the version that elm.json names
pub(super) struct Package {
    pub directory: PathBuf,
    /// Whether the project depends on it directly. Only then can it import the modules.
    pub is_direct: bool,
}

impl Package {
    fn files(&self) -> impl Iterator<Item = PathBuf> {
        let entries = WalkDir::new(self.directory.join("src"))
            .into_iter()
            .flatten();
        entries
            .map(|entry| entry.into_path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "elm"))
    }

    /// The modules that the package has for others, or `None` where its elm.json does not say
    fn exposed_modules(&self) -> Option<Vec<String>> {
        let text = fs::read_to_string(self.directory.join("elm.json")).ok()?;
        let json: serde_json::Value = serde_json::from_str(&text).ok()?;
        // They are in one list, or in several with a title each
        let listed = match &json["exposed-modules"] {
            serde_json::Value::Object(titled) => titled.values().collect(),
            listed => vec![listed],
        };
        let names = listed.into_iter().filter_map(|list| list.as_array());
        let names = names.flatten().filter_map(|name| name.as_str());
        Some(names.map(str::to_string).collect())
    }
}

#[derive(Debug)]
pub(super) struct PackageModule {
    pub declared: Declared,
    exposing: ExposingInfo,
    is_importable: bool,
}

impl PackageModule {
    /// Whether the module lets others see a name
    pub fn exposes(&self, namespace: Namespace, name: &str) -> bool {
        self.declared.has(namespace, name)
            && match &self.exposing {
                ExposingInfo::All => true,
                ExposingInfo::Explicit(listed) => self.is_in(listed, namespace, name),
            }
    }

    /// Whether an exposing list of this module, its own or that of an import, has a name
    pub fn is_in(&self, listed: &[String], namespace: Namespace, name: &str) -> bool {
        exposed_in(listed, &self.declared, namespace, name)
    }
}

/// The packages of a project
#[derive(Debug, Default)]
pub struct PackageIndex {
    /// The declarations by their name, alone and with the module in front
    symbols: HashMap<String, Vec<GlobalSymbol>>,
    modules: BTreeMap<String, PackageModule>,
}

impl PackageIndex {
    pub(super) fn read(parser: &ElmParser, packages: &[Package]) -> Self {
        let files: Vec<(&Package, PathBuf)> = packages
            .iter()
            .flat_map(|package| package.files().map(move |path| (package, path)))
            .collect();
        let exposed: HashMap<&Path, Option<Vec<String>>> = packages
            .iter()
            .map(|package| (package.directory.as_path(), package.exposed_modules()))
            .collect();
        // Read on several threads, and entered in the order of the files
        let read = in_parallel(&files, |(_, path)| read_file(parser, path).ok());
        let mut index = Self::default();
        for ((package, _), file) in files.iter().zip(read) {
            let Some((uri, parsed)) = file.and_then(|file| Some((file.uri, file.parsed?))) else {
                continue;
            };
            let Some(module) = parsed.module_name else {
                continue;
            };
            for symbol in parsed.symbols.iter().filter(|symbol| symbol.is_top_level) {
                let global = GlobalSymbol::new(symbol, &module, &uri);
                for name in [format!("{module}.{}", symbol.name), symbol.name.clone()] {
                    index.symbols.entry(name).or_default().push(global.clone());
                }
            }
            let exposed = exposed[package.directory.as_path()].as_ref();
            let is_exposed = exposed.is_none_or(|modules| modules.contains(&module));
            let read = PackageModule {
                declared: Declared::from_symbols(&parsed.symbols),
                exposing: parsed.exposing,
                is_importable: package.is_direct && is_exposed,
            };
            index.modules.entry(module).or_insert(read);
        }
        index
    }

    /// The first declaration of this name, which can have its module in front
    pub fn definition(&self, name: &str) -> Option<&GlobalSymbol> {
        self.symbols.get(name)?.first()
    }

    pub(super) fn module(&self, name: &str) -> Option<&PackageModule> {
        self.modules.get(name)
    }

    /// The modules that the project can import a name from, each with the entry
    /// of an exposing list that brings it
    pub(super) fn importable(&self, namespace: Namespace, name: &str) -> Vec<(&str, String)> {
        self.modules
            .iter()
            .filter(|(_, module)| module.is_importable && module.exposes(namespace, name))
            .map(|(called, module)| (called.as_str(), module.declared.entry_for(namespace, name)))
            .collect()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A package of the tests with these files below src
    pub fn package(dir: &TempDir, name: &str, exposed: &str, files: &[(&str, &str)]) -> Package {
        let directory = dir.path().join(name);
        fs::create_dir_all(directory.join("src")).unwrap();
        let json = format!(r#"{{ "exposed-modules": {exposed} }}"#);
        fs::write(directory.join("elm.json"), json).unwrap();
        for (path, content) in files {
            fs::write(directory.join("src").join(path), content).unwrap();
        }
        Package {
            directory,
            is_direct: true,
        }
    }

    pub const SHELF: &str = "module Shelf exposing (Book(..), Box, Size, first)\n\n\ntype Book\n    = Novel\n    | Essay Int\n\n\ntype Box\n    = Closed Int\n\n\ntype alias Size =\n    { width : Int }\n\n\nfirst : Book\nfirst =\n    Novel\n\n\nsecret : Book\nsecret =\n    Novel\n";

    #[test]
    fn a_package_has_what_its_modules_expose_and_the_project_what_it_can_import_of_that() {
        let dir = TempDir::new().unwrap();
        let inner = "module Inner exposing (..)\n\n\ntype Part\n    = Essay\n\n\nfirst : Int\nfirst =\n    1\n";
        let far = "module Far exposing (..)\n\n\nfirst : Int\nfirst =\n    1\n";
        let files = [("Shelf.elm", SHELF), ("Inner.elm", inner)];
        let near = package(&dir, "near", r#"{ "Things": ["Shelf"] }"#, &files);
        let mut indirect = package(&dir, "far", r#"["Far"]"#, &[("Far.elm", far)]);
        indirect.is_direct = false;
        let index = PackageIndex::read(&ElmParser::new(), &[near, indirect]);

        let from = |namespace, name: &str| index.importable(namespace, name);
        let of_shelf = |entry: &str| vec![("Shelf", entry.to_string())];
        assert_eq!(from(Namespace::Value, "first"), of_shelf("first"));
        assert_eq!(from(Namespace::Type, "Box"), of_shelf("Box"));
        assert_eq!(from(Namespace::Constructor, "Essay"), of_shelf("Book(..)"));
        assert_eq!(from(Namespace::Constructor, "Size"), of_shelf("Size"));
        assert_eq!(from(Namespace::Constructor, "Closed"), []);
        assert_eq!(from(Namespace::Value, "secret"), []);

        let inner = index.module("Inner").unwrap();
        assert!(inner.exposes(Namespace::Constructor, "Essay"));
        assert!(index
            .module("Far")
            .unwrap()
            .exposes(Namespace::Value, "first"));
        // Where they are declared is known of the others too
        assert!(index.definition("Shelf.secret").is_some());
        assert!(index.definition("Closed").is_none() && index.definition("Box").is_some());
    }
}
