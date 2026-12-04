//! The syntax tree and the text of each file of the index.

use std::collections::HashMap;
use tree_sitter::Tree;

#[derive(Default)]
pub struct TypeChecker {
    files: HashMap<String, (Tree, String)>,
}

impl TypeChecker {
    pub fn index_file(&mut self, uri: &str, source: &str, tree: Tree) {
        self.files
            .insert(uri.to_string(), (tree, source.to_string()));
    }

    pub fn invalidate_file(&mut self, uri: &str) {
        self.files.remove(uri);
    }

    pub fn indexed_files(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    pub fn get_tree(&self, uri: &str) -> Option<&Tree> {
        self.files.get(uri).map(|(tree, _)| tree)
    }

    pub fn get_source(&self, uri: &str) -> Option<&str> {
        self.files.get(uri).map(|(_, source)| source.as_str())
    }
}
