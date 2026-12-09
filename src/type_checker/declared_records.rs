//! The records that the project declares, read once for the questions that
//! tell a record by its fields.
//!
//! A field rename asks, at each use whose record nothing types, which
//! aliases have the fields that the use names. Reading every declaration of
//! every module for each of them cost a project of a thousand modules most
//! of a rename; this reads them once, until a file changes, and finds the
//! records of a field through the field's name.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{FieldDefinition, TargetTypeAlias, TypeChecker};

/// A record that a type alias is, or that a variant of a custom type holds
#[derive(Debug)]
struct DeclaredRecord {
    uri: String,
    module: String,
    /// The alias, or the custom type
    type_name: String,
    /// The node of the alias's or the custom type's declaration
    declaration: usize,
    /// Each field's name, with the node of the name
    fields: HashMap<String, usize>,
}

impl DeclaredRecord {
    /// The definition of its field `field`
    fn definition(&self, field: &str) -> Option<FieldDefinition> {
        Some(FieldDefinition {
            name: field.to_string(),
            node_id: *self.fields.get(field)?,
            type_alias_name: Some(self.type_name.clone()),
            type_alias_node_id: Some(self.declaration),
            module_name: self.module.clone(),
            uri: self.uri.clone(),
        })
    }

    /// Whether it is the type that `target` names
    fn is(&self, target: &TargetTypeAlias) -> bool {
        self.type_name == target.name && self.module == target.module
    }
}

/// The records of the project, and those that have each field
#[derive(Debug, Default)]
pub(super) struct DeclaredRecords {
    /// In the order of the declarations, and of the variants in each
    records: Vec<DeclaredRecord>,
    /// The records that have a field of the name, by their place in `records`
    by_field: HashMap<String, Vec<usize>>,
}

impl DeclaredRecords {
    /// Of the declarations that have a field `field`, the first record of
    /// each that `holds`: an alias is one record, a custom type the records
    /// of its variants
    fn first_of_each<'a>(
        &'a self,
        field: &str,
        holds: impl Fn(&DeclaredRecord) -> bool + 'a,
    ) -> impl Iterator<Item = &'a DeclaredRecord> + 'a {
        let mut declarations = HashSet::new();
        self.by_field
            .get(field)
            .into_iter()
            .flatten()
            .map(|&index| &self.records[index])
            .filter(move |record| holds(record))
            .filter(move |record| declarations.insert((record.uri.as_str(), record.declaration)))
    }
}

impl TypeChecker {
    /// The records that the project declares, read the first time a question
    /// needs them
    pub(super) fn declared_records(&self) -> Arc<DeclaredRecords> {
        let mut kept = self
            .records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        kept.get_or_insert_with(|| Arc::new(self.read_declared_records()))
            .clone()
    }

    fn read_declared_records(&self) -> DeclaredRecords {
        let mut found = DeclaredRecords::default();
        // A file whose text has no word after `type` declares no type, and
        // is not parsed for it
        let declaring = self
            .files
            .iter()
            .filter(|(_, file)| !file.declarable().custom_types.is_empty());
        for (uri, file) in declaring {
            let Some(tree) = file.tree() else { continue };
            let source = file.source.as_str();
            let module = self.get_module_name(uri, source);
            let root = tree.root_node();
            let mut cursor = root.walk();
            for declaration in root.children(&mut cursor) {
                let records = match declaration.kind() {
                    "type_alias_declaration" => declaration
                        .child_by_field_name("typeExpression")
                        .and_then(|body| self.find_record_type_node(body))
                        .into_iter()
                        .collect(),
                    "type_declaration" => {
                        let mut variants = declaration.walk();
                        let records: Vec<_> = declaration
                            .children(&mut variants)
                            .filter(|variant| variant.kind() == "union_variant")
                            .filter_map(|variant| self.find_record_in_union_variant(variant))
                            .collect();
                        records
                    }
                    _ => continue,
                };
                let Some(type_name) = declaration
                    .child_by_field_name("name")
                    .map(|name| &source[name.byte_range()])
                else {
                    continue;
                };
                for record in records {
                    let mut cursor = record.walk();
                    let fields: HashMap<String, usize> = record
                        .children(&mut cursor)
                        .filter(|field| field.kind() == "field_type")
                        .filter_map(|field| field.child_by_field_name("name"))
                        .map(|name| (source[name.byte_range()].to_string(), name.id()))
                        .collect();
                    let index = found.records.len();
                    for field in fields.keys() {
                        found.by_field.entry(field.clone()).or_default().push(index);
                    }
                    found.records.push(DeclaredRecord {
                        uri: uri.clone(),
                        module: module.clone(),
                        type_name: type_name.to_string(),
                        declaration: declaration.id(),
                        fields,
                    });
                }
            }
        }
        found
    }

    /// Whether the type `target` has a field `field`, and how many other
    /// aliases and custom types have one
    pub(super) fn count_field_candidates(
        &self,
        field: &str,
        target: &TargetTypeAlias,
    ) -> (bool, usize) {
        let records = self.declared_records();
        let (target_has, others): (Vec<_>, Vec<_>) = records
            .first_of_each(field, |_| true)
            .partition(|record| record.is(target));
        (!target_has.is_empty(), others.len())
    }

    /// The type alias, or the custom type around a record, that holds all the
    /// given fields, `target_field` among them, where only one does. Where
    /// `complete`, the fields are all of the record's, as a record literal
    /// writes them, and the alias has no other. Several that hold them tell
    /// nothing about which one the record is, and give none.
    pub(super) fn find_type_alias_by_fields(
        &self,
        record_fields: &[String],
        target_field: &str,
        complete: bool,
    ) -> Option<FieldDefinition> {
        let wanted: HashSet<&String> = record_fields.iter().collect();
        let records = self.declared_records();
        let mut candidates = records
            .first_of_each(target_field, |record| {
                wanted
                    .iter()
                    .all(|field| record.fields.contains_key(*field))
            })
            .filter(|record| !complete || record.fields.len() == wanted.len());
        match (candidates.next(), candidates.next()) {
            (Some(only), None) => only.definition(target_field),
            _ => None,
        }
    }
}
