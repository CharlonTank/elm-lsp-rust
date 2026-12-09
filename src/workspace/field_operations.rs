//! Field operations for the Elm workspace.
//!
//! Contains functions for removing fields from type aliases and
//! finding field usages across the workspace.

use std::collections::HashMap;
use tower_lsp::lsp_types::*;

use crate::binder::BoundSymbolKind;
use crate::pattern_scope::{name_taken, pattern_scope, variable_uses};
use crate::type_checker::{FieldDefinition, TargetTypeAlias};

use super::{
    FieldInfo, FieldUsage, FieldUsageType, RecordLeftBehind, RemoveFieldResult, SymbolReference,
    Workspace,
};

impl Workspace {
    /// Get all usages of a field across the workspace
    pub fn get_field_usages(
        &self,
        field_name: &str,
        definition: &FieldDefinition,
    ) -> Vec<FieldUsage> {
        let mut usages = Vec::new();

        // Get all field references using the type checker
        let references = self.find_field_references(field_name, definition);

        for r in &references {
            // Skip Evergreen migration files
            if r.uri.path().contains("/Evergreen/") {
                continue;
            }

            let path = match r.uri.to_file_path() {
                Ok(p) => p,
                Err(_) => continue,
            };

            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(_) => continue,
            };

            // A use of the variable that a record pattern binds is told apart by
            // the reference itself, as a use is anywhere a value goes
            let (usage_type, full_range, replacement_text) =
                if r.kind == Some(BoundSymbolKind::FunctionParameter) {
                    (FieldUsageType::PatternVariable, Some(r.range), None)
                } else {
                    self.classify_field_usage(&content, r.range.start, field_name)
                };

            // Get context line
            let context = content
                .lines()
                .nth(r.range.start.line as usize)
                .map(|l| l.trim().to_string())
                .unwrap_or_default();

            // Get module name
            let module_name = self
                .find_module_by_path(&path)
                .map(|m| m.module_name.clone())
                .unwrap_or_default();

            usages.push(FieldUsage {
                uri: r.uri.to_string(),
                line: r.range.start.line,
                character: r.range.start.character,
                usage_type,
                context,
                module_name,
                full_range,
                replacement_text,
            });
        }

        usages
    }

    /// Classify a field usage and determine its full range for removal
    /// Returns (usage_type, range, optional_replacement_text)
    fn classify_field_usage(
        &self,
        content: &str,
        position: Position,
        field_name: &str,
    ) -> (FieldUsageType, Option<Range>, Option<String>) {
        let tree = match self.parser.parse(content) {
            Some(t) => t,
            None => {
                return (FieldUsageType::FieldAccess, None, None);
            }
        };

        let point = tree_sitter::Point {
            row: position.line as usize,
            column: position.character as usize,
        };

        let node = match tree.root_node().descendant_for_point_range(point, point) {
            Some(n) => n,
            None => {
                return (FieldUsageType::FieldAccess, None, None);
            }
        };

        // The name of the field, then what writes it: its record type, a field
        // of a record, a lower pattern of a record pattern, an access or an
        // accessor. Nothing further away, which holds the name otherwise.
        for n in std::iter::successors(Some(node), |n| n.parent()).take(3) {
            match n.kind() {
                "field_type" => {
                    // Field in type definition: { name : String }
                    let (range, replacement) = self.get_field_definition_range(&n, content);
                    return (FieldUsageType::Definition, Some(range), replacement);
                }
                "field" => {
                    // Could be record literal or record update
                    if let Some(parent) = n.parent() {
                        if parent.kind() == "record_expr" {
                            // Check if it's a record update
                            if self.is_record_update(&parent) {
                                let (range, replacement) =
                                    self.get_record_update_field_range(&parent, &n, content);
                                return (FieldUsageType::RecordUpdate, Some(range), replacement);
                            } else {
                                let range = self.get_field_assignment_range(&n, content);
                                return (FieldUsageType::RecordLiteral, Some(range), None);
                            }
                        }
                    }
                }
                "record_pattern" => {
                    // Field in record pattern: { name }
                    let (range, replacement) =
                        self.get_pattern_field_range(&n, content, field_name);
                    return (FieldUsageType::RecordPattern, Some(range), replacement);
                }
                "field_access_expr" => {
                    // Field access: user.name
                    let range = Range {
                        start: Position::new(
                            n.start_position().row as u32,
                            n.start_position().column as u32,
                        ),
                        end: Position::new(
                            n.end_position().row as u32,
                            n.end_position().column as u32,
                        ),
                    };
                    return (FieldUsageType::FieldAccess, Some(range), None);
                }
                "field_accessor_function_expr" => {
                    // Field accessor: .name
                    let range = Range {
                        start: Position::new(
                            n.start_position().row as u32,
                            n.start_position().column as u32,
                        ),
                        end: Position::new(
                            n.end_position().row as u32,
                            n.end_position().column as u32,
                        ),
                    };
                    return (FieldUsageType::FieldAccessor, Some(range), None);
                }
                _ => {}
            }
        }

        // Default to field access if we can't determine
        (FieldUsageType::FieldAccess, None, None)
    }

    /// Whether a record_expr updates a record, `{ record | … }`
    fn is_record_update(&self, node: &tree_sitter::Node) -> bool {
        node.child_by_field_name("baseRecord").is_some()
    }

    /// The stretch to remove for a field of a record type, with a comma. The
    /// only field of an extensible record, `{ a | field : T }`, takes the
    /// record along and leaves `a` in its place.
    fn get_field_definition_range(
        &self,
        field_node: &tree_sitter::Node,
        content: &str,
    ) -> (Range, Option<String>) {
        if let Some(range) = separated_item_range(*field_node, content) {
            return (range, None);
        }
        let base = field_node.parent().and_then(|record| {
            let mut cursor = record.walk();
            let base = record
                .children(&mut cursor)
                .find(|child| child.kind() == "record_base_identifier");
            base.map(|base| (record, content[base.byte_range()].to_string()))
        });
        match base {
            Some((record, base)) => (node_range(record), Some(base)),
            None => (node_range(*field_node), None),
        }
    }

    /// The stretch to remove for a field of a record or of an update, with a comma
    fn get_field_assignment_range(&self, field_node: &tree_sitter::Node, content: &str) -> Range {
        separated_item_range(*field_node, content).unwrap_or_else(|| node_range(*field_node))
    }

    /// The stretch to remove for a field of an update, with the text that
    /// replaces it: a field with a comma, or the whole update where the field
    /// is its only one, which leaves the record that it updates
    fn get_record_update_field_range(
        &self,
        record_node: &tree_sitter::Node,
        field_node: &tree_sitter::Node,
        content: &str,
    ) -> (Range, Option<String>) {
        if let Some(range) = separated_item_range(*field_node, content) {
            return (range, None);
        }
        let mut cursor = record_node.walk();
        let base = record_node
            .children(&mut cursor)
            .find(|child| child.kind() == "record_base_identifier")
            .map(|base| content[base.byte_range()].to_string());
        (node_range(*record_node), base)
    }

    /// The stretch to remove for a name of a record pattern, with a comma, or
    /// the whole pattern with `_` to replace it where the name is its only one
    fn get_pattern_field_range(
        &self,
        record_pattern_node: &tree_sitter::Node,
        content: &str,
        field_name: &str,
    ) -> (Range, Option<String>) {
        let mut cursor = record_pattern_node.walk();
        let name = record_pattern_node.children(&mut cursor).find(|child| {
            child.kind() == "lower_pattern" && &content[child.byte_range()] == field_name
        });
        match name.and_then(|name| separated_item_range(name, content)) {
            Some(range) => (range, None),
            None => (node_range(*record_pattern_node), Some("_".to_string())),
        }
    }

    /// Prepare to remove a field - analyze usages and return info
    pub fn prepare_remove_field(
        &self,
        uri: &Url,
        line: u32,
        character: u32,
    ) -> Option<(String, String, Vec<String>, Vec<FieldUsage>)> {
        // Find the field at this position
        let path = uri.to_file_path().ok()?;
        let content = std::fs::read_to_string(&path).ok()?;

        let tree = self.parser.parse(&content)?;
        let point = tree_sitter::Point {
            row: line as usize,
            column: character as usize,
        };

        let node = tree.root_node().descendant_for_point_range(point, point)?;

        // Find the type alias and field name
        let (type_alias_name, field_name, all_fields) =
            self.find_field_at_position(node, &content)?;

        // Get field definition
        let definition = self
            .type_checker
            .find_field_definition(uri.as_str(), node, &content)?;

        // Get all usages
        let mut usages = self.get_field_usages(&field_name, &definition);
        usages.extend(self.constructor_usages(uri, &type_alias_name, &field_name, &all_fields));
        // A use within the stretch that another one takes out or replaces is
        // gone with it, as `draft.title` in `{ draft | title = draft.title }`
        // and an argument of the constructor that goes
        let stretches: Vec<(String, Range)> = usages
            .iter()
            .filter_map(|usage| Some((usage.uri.clone(), usage.full_range?)))
            .collect();
        usages.retain(|usage| {
            usage.full_range.is_none_or(|range| {
                !stretches.iter().any(|(uri, outer)| {
                    *uri == usage.uri && *outer != range && contains(*outer, range)
                })
            })
        });

        Some((type_alias_name, field_name, all_fields, usages))
    }

    /// The uses of the constructor of the record alias `alias`, which `uri`
    /// declares, that change once its field `field` of `fields` is gone. A
    /// call that gives the constructor the field's argument loses that
    /// argument. Elsewhere, as where `Json.Decode.map4` is given the
    /// constructor, it becomes a function that takes the field's argument as
    /// well and leaves it, so that what gives it that argument still fits.
    fn constructor_usages(
        &self,
        uri: &Url,
        alias: &str,
        field: &str,
        fields: &[String],
    ) -> Vec<FieldUsage> {
        let (Some(module), Some(at)) = (
            self.declared_module_name(uri),
            fields.iter().position(|name| name == field),
        ) else {
            return Vec::new();
        };
        let mut files: HashMap<Url, Option<(String, tree_sitter::Tree)>> = HashMap::new();
        let mut usages = Vec::new();
        for reference in self.find_module_aware_references(alias, module, uri, None) {
            if reference.kind != Some(BoundSymbolKind::UnionConstructor)
                || reference.uri.path().contains("/Evergreen/")
            {
                continue;
            }
            let file = files.entry(reference.uri.clone()).or_insert_with(|| {
                let content = std::fs::read_to_string(reference.uri.to_file_path().ok()?).ok()?;
                let tree = self.parser.parse(&content)?;
                Some((content, tree))
            });
            let Some((content, tree)) = file.as_ref() else {
                continue;
            };
            let point = tree_sitter::Point::new(
                reference.range.start.line as usize,
                reference.range.start.character as usize,
            );
            let Some(constructor) = tree
                .root_node()
                .descendant_for_point_range(point, point)
                .and_then(|node| {
                    std::iter::successors(Some(node), |node| node.parent())
                        .find(|node| node.kind() == "value_expr")
                })
            else {
                continue;
            };
            let call = constructor.parent().filter(|call| {
                call.kind() == "function_call_expr"
                    && call.child_by_field_name("target") == Some(constructor)
            });
            let arguments: Vec<tree_sitter::Node> = call
                .map(|call| {
                    let mut cursor = call.walk();
                    call.children_by_field_name("arg", &mut cursor).collect()
                })
                .unwrap_or_default();
            let (range, replacement) = match arguments.get(at) {
                // The argument, with what parts it from the one before it
                Some(argument) => {
                    let before = at.checked_sub(1).map_or(constructor, |at| arguments[at]);
                    let range = Range {
                        start: node_range(before).end,
                        end: node_range(*argument).end,
                    };
                    (range, String::new())
                }
                None => (
                    node_range(constructor),
                    leaving_argument(&content[constructor.byte_range()], &fields[..at], content),
                ),
            };
            let line = reference.range.start.line;
            usages.push(FieldUsage {
                uri: reference.uri.to_string(),
                line,
                character: reference.range.start.character,
                usage_type: FieldUsageType::ConstructorUse,
                context: content
                    .lines()
                    .nth(line as usize)
                    .map(|text| text.trim().to_string())
                    .unwrap_or_default(),
                module_name: self
                    .declared_module_name(&reference.uri)
                    .unwrap_or_default()
                    .to_string(),
                full_range: Some(range),
                replacement_text: Some(replacement),
            });
        }
        usages
    }

    /// The type alias, the field and the fields of its record, where `node`
    /// is the name of a field of a type alias
    fn find_field_at_position(
        &self,
        node: tree_sitter::Node,
        content: &str,
    ) -> Option<(String, String, Vec<String>)> {
        let field = std::iter::successors(Some(node), |node| node.parent())
            .find(|node| node.kind() == "field_type")?;
        let name = field.child_by_field_name("name")?;
        if !name.byte_range().contains(&node.start_byte()) {
            return None;
        }
        let alias = std::iter::successors(Some(field), |node| node.parent())
            .find(|node| node.kind() == "type_alias_declaration")?;
        let alias_name = alias.child_by_field_name("name")?;
        Some((
            content[alias_name.byte_range()].to_string(),
            content[name.byte_range()].to_string(),
            fields_beside(field, content),
        ))
    }

    /// The fields of the record that the field `definition` belongs to
    pub fn record_fields(&self, definition: &FieldDefinition) -> Vec<String> {
        let (Some(tree), Some(source)) = (
            self.type_checker.get_tree(&definition.uri),
            self.type_checker.get_source(&definition.uri),
        ) else {
            return Vec::new();
        };
        Self::find_node_by_id(tree.root_node(), definition.node_id)
            .and_then(|name| name.parent())
            .map(|field| fields_beside(field, source))
            .unwrap_or_default()
    }

    /// Remove a field from a type alias and update all usages
    pub fn remove_field(
        &self,
        type_name: &str,
        field_name: &str,
        total_fields: usize,
        usages: &[FieldUsage],
    ) -> anyhow::Result<RemoveFieldResult> {
        // 1. Validate: can't remove if only 1 field
        if total_fields <= 1 {
            return Ok(RemoveFieldResult::error(
                "Cannot remove the only field from a type alias",
            ));
        }

        // 4. Create text edits
        let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();

        // Count usages by type for the message
        let mut replaced_accesses = 0;
        let mut replaced_accessors = 0;
        let mut replaced_variables = 0;
        let mut removed_patterns = 0;
        let mut removed_literals = 0;
        let mut removed_updates = 0;
        let mut changed_constructors = 0;
        // What takes the place of a value that the field gave
        let todo = format!("(Debug.todo \"FIXME: Field Removal: {}\")", field_name);

        for usage in usages {
            let usage_uri =
                Url::parse(&usage.uri).map_err(|_| anyhow::anyhow!("Invalid usage URI"))?;

            if let Some(range) = usage.full_range {
                let edit = match usage.usage_type {
                    FieldUsageType::Definition => {
                        // Use replacement_text if provided (for first field case), otherwise remove
                        TextEdit {
                            range,
                            new_text: usage.replacement_text.clone().unwrap_or_default(),
                        }
                    }
                    FieldUsageType::FieldAccess => {
                        replaced_accesses += 1;
                        TextEdit {
                            range,
                            new_text: todo.clone(),
                        }
                    }
                    FieldUsageType::PatternVariable => {
                        replaced_variables += 1;
                        TextEdit {
                            range,
                            new_text: todo.clone(),
                        }
                    }
                    FieldUsageType::FieldAccessor => {
                        // Replace with lambda that returns Debug.todo
                        replaced_accessors += 1;
                        TextEdit {
                            range,
                            new_text: format!(
                                "(\\_ -> Debug.todo \"FIXME: Field Removal: {}\")",
                                field_name
                            ),
                        }
                    }
                    FieldUsageType::RecordPattern => {
                        removed_patterns += 1;
                        // A pattern of that name alone becomes `_`
                        TextEdit {
                            range,
                            new_text: usage.replacement_text.clone().unwrap_or_default(),
                        }
                    }
                    FieldUsageType::RecordLiteral => {
                        removed_literals += 1;
                        TextEdit {
                            range,
                            new_text: String::new(),
                        }
                    }
                    FieldUsageType::ConstructorUse => {
                        changed_constructors += 1;
                        TextEdit {
                            range,
                            new_text: usage.replacement_text.clone().unwrap_or_default(),
                        }
                    }
                    FieldUsageType::RecordUpdate => {
                        removed_updates += 1;
                        // Use replacement_text if provided (for single-field update case)
                        TextEdit {
                            range,
                            new_text: usage.replacement_text.clone().unwrap_or_default(),
                        }
                    }
                };

                changes.entry(usage_uri).or_default().push(edit);
            }
        }

        // 5. Sort edits in reverse order within each file to avoid offset issues
        Self::sort_edits_reverse(&mut changes);

        // 6. Build message
        let message = {
            let mut parts = vec![format!(
                "Removed field '{}' from '{}'",
                field_name, type_name
            )];

            if replaced_accesses > 0 {
                parts.push(format!(
                    "replaced {} field access(es) with Debug.todo",
                    replaced_accesses
                ));
            }
            if replaced_accessors > 0 {
                parts.push(format!(
                    "replaced {} field accessor(s) with Debug.todo",
                    replaced_accessors
                ));
            }
            if removed_patterns > 0 {
                parts.push(format!(
                    "removed from {} record pattern(s)",
                    removed_patterns
                ));
            }
            if replaced_variables > 0 {
                parts.push(format!(
                    "replaced {} use(s) of a record pattern's variable with Debug.todo",
                    replaced_variables
                ));
            }
            if removed_literals > 0 {
                parts.push(format!(
                    "removed from {} record literal(s)",
                    removed_literals
                ));
            }
            if removed_updates > 0 {
                parts.push(format!("removed from {} record update(s)", removed_updates));
            }
            if changed_constructors > 0 {
                parts.push(format!(
                    "took the field's argument out of {} use(s) of the {} constructor",
                    changed_constructors, type_name
                ));
            }

            if parts.len() == 1 {
                parts[0].clone()
            } else {
                format!("{}, {}", parts[0], parts[1..].join(", "))
            }
        };

        Ok(RemoveFieldResult::success(&message, changes))
    }

    /// Get field info at a given position in a file
    pub fn get_field_at_position(
        &self,
        uri: &Url,
        position: Position,
        content: &str,
    ) -> Option<FieldInfo> {
        // Use the cached tree from the type checker to ensure node IDs match
        let tree = match self.type_checker.get_tree(uri.as_str()) {
            Some(t) => t,
            None => {
                return None;
            }
        };
        let root = tree.root_node();

        // Find the node at the position
        let point = tree_sitter::Point::new(position.line as usize, position.character as usize);
        let node = match Self::find_node_at_point(root, point) {
            Some(n) => n,
            None => {
                return None;
            }
        };

        // Check if this is a field reference
        let field_def = self
            .type_checker
            .find_field_definition(uri.as_str(), node, content);
        let field_def = field_def?;

        // Calculate the range for just the field name
        let range = Range {
            start: Position::new(
                node.start_position().row as u32,
                node.start_position().column as u32,
            ),
            end: Position::new(
                node.end_position().row as u32,
                node.end_position().column as u32,
            ),
        };

        Some(FieldInfo {
            name: field_def.name.clone(),
            range,
            definition: field_def,
        })
    }

    /// Find all references to a record field using type inference
    pub fn find_field_references(
        &self,
        field_name: &str,
        definition: &FieldDefinition,
    ) -> Vec<SymbolReference> {
        let mut references = Vec::new();
        let target = target_of(definition);

        // Include the definition itself - use cached tree for correct node IDs
        if let Some(tree) = self.type_checker.get_tree(&definition.uri) {
            if let Some(node) = Self::find_node_by_id(tree.root_node(), definition.node_id) {
                let range = Range {
                    start: Position::new(
                        node.start_position().row as u32,
                        node.start_position().column as u32,
                    ),
                    end: Position::new(
                        node.end_position().row as u32,
                        node.end_position().column as u32,
                    ),
                };
                if let Ok(def_uri) = Url::parse(&definition.uri) {
                    references.push(SymbolReference {
                        uri: def_uri,
                        range,
                        is_definition: true,
                        kind: Some(BoundSymbolKind::FieldType),
                        type_context: definition.type_alias_name.clone(),
                    });
                }
            }
        }

        // Search through all indexed files for field usages
        for (_module, file_uri) in self.iter_non_evergreen_modules() {
            // Use cached tree and source for correct node IDs
            let tree = match self.type_checker.get_tree(file_uri.as_str()) {
                Some(t) => t,
                None => continue,
            };

            let content = match self.type_checker.get_source(file_uri.as_str()) {
                Some(c) => c,
                None => continue,
            };

            // Find all field usages in this file
            let usages = Self::find_field_usages_in_tree(tree, content, field_name);

            for node in usages {
                // Skip the definition itself (already added)
                if file_uri.as_str() == definition.uri && node.id() == definition.node_id {
                    continue;
                }
                let found = self.owner_of_field(file_uri.as_str(), node, content, target.as_ref());
                let Some(found) = found else { continue };
                if found.type_alias_name != definition.type_alias_name
                    || found.module_name != definition.module_name
                {
                    continue;
                }
                let is_record_pattern = node.parent().map(|p| p.kind()) == Some("record_pattern");
                references.push(SymbolReference {
                    uri: file_uri.clone(),
                    range: node_range(node),
                    is_definition: false,
                    kind: Some(if is_record_pattern {
                        BoundSymbolKind::RecordPatternField
                    } else {
                        BoundSymbolKind::FieldType
                    }),
                    type_context: definition.type_alias_name.clone(),
                });
                // A record pattern binds a variable of the field's name: its
                // uses go with the field
                if let Some(scope) = is_record_pattern.then(|| pattern_scope(node)).flatten() {
                    for variable in variable_uses(scope, field_name, content) {
                        references.push(SymbolReference {
                            uri: file_uri.clone(),
                            range: node_range(variable),
                            is_definition: false,
                            kind: Some(BoundSymbolKind::FunctionParameter),
                            type_context: definition.type_alias_name.clone(),
                        });
                    }
                }
            }
        }

        Self::deduplicate_references(&mut references);
        references
    }

    /// The field that the field name `node` of the file `uri` is of. With a
    /// target, a match on the fields alone counts only for the alias whose
    /// field is changed.
    fn owner_of_field(
        &self,
        uri: &str,
        node: tree_sitter::Node,
        content: &str,
        target: Option<&TargetTypeAlias>,
    ) -> Option<FieldDefinition> {
        match target {
            Some(target) => self
                .type_checker
                .find_field_definition_with_target(uri, node, content, target),
            None => self.type_checker.find_field_definition(uri, node, content),
        }
    }

    /// The extensible records, `{ a | … }`, that have the field of
    /// `definition`, that a use of their function gives a record of its
    /// alias, but that
    /// are not told to stand for it, as other uses give records of other
    /// types, or of types not known. A change of the field leaves them as
    /// they are, and the uses that give them the alias may then not compile.
    /// One for each line.
    pub fn records_left_behind(&self, definition: &FieldDefinition) -> Vec<RecordLeftBehind> {
        let Some(target) = target_of(definition) else {
            return Vec::new();
        };
        let mut left = Vec::new();
        for (_module, file_uri) in self.iter_non_evergreen_modules() {
            let (Some(tree), Some(content)) = (
                self.type_checker.get_tree(file_uri.as_str()),
                self.type_checker.get_source(file_uri.as_str()),
            ) else {
                continue;
            };
            for node in Self::find_field_usages_in_tree(tree, content, &definition.name) {
                let Some(field) = node.parent().filter(|field| field.kind() == "field_type") else {
                    continue;
                };
                let extensible = field.parent().filter(|record| {
                    let mut cursor = record.walk();
                    let mut parts = record.children(&mut cursor);
                    parts.any(|part| part.kind() == "record_base_identifier")
                });
                let Some(record) = extensible else {
                    continue;
                };
                let line = node.start_position().row as u32;
                let uri = file_uri.as_str();
                let known = left
                    .last()
                    .is_some_and(|last: &RecordLeftBehind| last.uri == uri && last.line == line);
                if known
                    || self
                        .owner_of_field(uri, node, content, Some(&target))
                        .is_some()
                    || !self
                        .type_checker
                        .record_given_alias(uri, record, content, &target)
                {
                    continue;
                }
                left.push(RecordLeftBehind {
                    uri: uri.to_string(),
                    line,
                    declared_in: declared_in(field, content),
                });
            }
        }
        left
    }

    /// The record patterns among `references` that could not bind a
    /// variable called `new_name`, as the name is taken where they bind it,
    /// each as its file and line
    pub fn record_patterns_taking(
        &self,
        references: &[SymbolReference],
        new_name: &str,
    ) -> Vec<String> {
        references
            .iter()
            .filter(|reference| reference.kind == Some(BoundSymbolKind::RecordPatternField))
            .filter(|reference| {
                let uri = reference.uri.as_str();
                let (Some(tree), Some(source)) = (
                    self.type_checker.get_tree(uri),
                    self.type_checker.get_source(uri),
                ) else {
                    return false;
                };
                let start = reference.range.start;
                let point = tree_sitter::Point::new(start.line as usize, start.character as usize);
                let field = tree
                    .root_node()
                    .descendant_for_point_range(point, point)
                    .and_then(|node| {
                        std::iter::successors(Some(node), |node| node.parent())
                            .find(|node| node.kind() == "lower_pattern")
                    });
                field.is_some_and(|field| name_taken(field, new_name, source))
            })
            .map(|reference| {
                let path = reference
                    .uri
                    .to_file_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|_| reference.uri.to_string());
                format!("{}:{}", path, reference.range.start.line + 1)
            })
            .collect()
    }

    /// The names in `tree` that may be the field `field_name`: of a record
    /// type, an access, an accessor, a record or an update, and a record
    /// pattern
    fn find_field_usages_in_tree<'t>(
        tree: &'t tree_sitter::Tree,
        source: &str,
        field_name: &str,
    ) -> Vec<tree_sitter::Node<'t>> {
        // From where the text writes the name, as most of a file is not about
        // the field: the name is then the node there, or one that holds that
        // node alone, such as the pattern of a variable
        let root = tree.root_node();
        source
            .match_indices(field_name)
            .filter_map(|(start, _)| {
                let range = start..start + field_name.len();
                let mut node = root.descendant_for_byte_range(range.start, range.end)?;
                while node.byte_range() == range {
                    if names_a_field(node) {
                        return Some(node);
                    }
                    node = node.parent()?;
                }
                None
            })
            .collect()
    }
}

/// Whether `name` is where a record type, an access, an accessor, a record,
/// an update or a record pattern names a field
fn names_a_field(name: tree_sitter::Node) -> bool {
    let Some(parent) = name.parent() else {
        return false;
    };
    match (name.kind(), parent.kind()) {
        (
            "lower_case_identifier",
            "field_type" | "field_access_expr" | "field_accessor_function_expr",
        ) => true,
        // A record's or an update's field, and not its value
        ("lower_case_identifier", "field") => parent.child(0) == Some(name),
        ("lower_pattern", "record_pattern") => true,
        _ => false,
    }
}

/// The names of the fields of the record type that `field` is a field of
fn fields_beside(field: tree_sitter::Node, content: &str) -> Vec<String> {
    let Some(record) = field.parent() else {
        return Vec::new();
    };
    let mut cursor = record.walk();
    let fields = record
        .children(&mut cursor)
        .filter(|child| child.kind() == "field_type")
        .filter_map(|child| child.child_by_field_name("name"))
        .map(|name| content[name.byte_range()].to_string())
        .collect();
    fields
}

/// The alias of the field `definition`, that a match on the fields alone
/// must be of
fn target_of(definition: &FieldDefinition) -> Option<TargetTypeAlias> {
    Some(TargetTypeAlias {
        name: definition.type_alias_name.clone()?,
        module: definition.module_name.clone(),
    })
}

/// The name of the function, port or alias whose annotation writes the type
/// that holds `node`
fn declared_in(node: tree_sitter::Node, content: &str) -> Option<String> {
    let mut ancestor = node.parent();
    while let Some(each) = ancestor {
        if matches!(
            each.kind(),
            "type_annotation" | "port_annotation" | "type_alias_declaration"
        ) {
            let name = each.child_by_field_name("name")?;
            return Some(content[name.byte_range()].to_string());
        }
        ancestor = each.parent();
    }
    None
}

/// The range of a node, its columns counted in bytes
/// A function that takes the arguments of the record constructor
/// `constructor` up to the removed field's, then that one, which it leaves:
/// `(\_ -> Sketch)`, `(\document _ -> Sketch document)`. The arguments before
/// it are named after their fields, with a number where `content` holds the
/// name already, so that no name of the file is shadowed.
fn leaving_argument(constructor: &str, before: &[String], content: &str) -> String {
    let mut names: Vec<String> = Vec::new();
    for field in before {
        let name = std::iter::once(field.clone())
            .chain((2..).map(|number| format!("{field}{number}")))
            .find(|name| !holds_name(content, name) && !names.contains(name))
            .unwrap_or_default();
        names.push(name);
    }
    if names.is_empty() {
        return format!("(\\_ -> {constructor})");
    }
    let names = names.join(" ");
    format!("(\\{names} _ -> {constructor} {names})")
}

/// Whether `content` holds `name` other than as a part of a longer name or
/// behind a dot, as a field in `.name` and `record.name` or a value of
/// another module in `Module.name`, which no variable shadows
fn holds_name(content: &str, name: &str) -> bool {
    let in_name = |c: char| c.is_alphanumeric() || c == '_';
    content.match_indices(name).any(|(at, _)| {
        let before = content[..at].chars().next_back();
        let after = content[at + name.len()..].chars().next();
        !before.is_some_and(|c| in_name(c) || c == '.') && !after.is_some_and(in_name)
    })
}

/// Whether the range `outer` holds the range `inner`
fn contains(outer: Range, inner: Range) -> bool {
    let at = |p: Position| (p.line, p.character);
    at(outer.start) <= at(inner.start) && at(inner.end) <= at(outer.end)
}

fn node_range(node: tree_sitter::Node) -> Range {
    Range {
        start: Position::new(
            node.start_position().row as u32,
            node.start_position().column as u32,
        ),
        end: Position::new(
            node.end_position().row as u32,
            node.end_position().column as u32,
        ),
    }
}

/// The stretch to remove for one item of a record whose items commas part:
/// a field of a record type, of a record or of an update, or a name of a
/// record pattern. The first item goes up to the next one, with the comma in
/// between, so that the next one takes its place behind the brace. Another
/// one goes with the comma in front of it: with its whole line, where the
/// comma begins the line and the item ends it, as `elm-format` lays out a
/// long record, and from the end of the item in front elsewhere. A comment
/// that stands behind the item on its line goes with that line. None for the
/// only item.
fn separated_item_range(item: tree_sitter::Node, content: &str) -> Option<Range> {
    let parent = item.parent()?;
    let mut cursor = parent.walk();
    let items: Vec<tree_sitter::Node> = parent
        .children(&mut cursor)
        .filter(|child| child.kind() == item.kind())
        .collect();
    let at = items.iter().position(|other| *other == item)?;
    let point = |p: tree_sitter::Point| Position::new(p.row as u32, p.column as u32);

    if at == 0 {
        let next = items.get(1)?;
        return Some(Range {
            start: point(item.start_position()),
            end: point(next.start_position()),
        });
    }
    let before = items[at - 1];
    let mut cursor = parent.walk();
    let comma = parent.children(&mut cursor).find(|child| {
        child.kind() == ","
            && child.start_byte() >= before.end_byte()
            && child.end_byte() <= item.start_byte()
    });
    let line_start = |byte: usize| content[..byte].rfind('\n').map_or(0, |at| at + 1);
    let begins_line = comma.is_some_and(|comma| {
        content[line_start(comma.start_byte())..comma.start_byte()]
            .trim()
            .is_empty()
    });
    let line_end = content[item.end_byte()..]
        .find('\n')
        .map(|at| item.end_byte() + at);
    let ends_line = line_end.is_some_and(|end| {
        let behind = content[item.end_byte()..end].trim();
        behind.is_empty() || behind.starts_with("--")
    });
    if let (true, true, Some(comma)) = (begins_line, ends_line, comma) {
        return Some(Range {
            start: Position::new(comma.start_position().row as u32, 0),
            end: Position::new(item.end_position().row as u32 + 1, 0),
        });
    }
    Some(Range {
        start: point(before.end_position()),
        end: point(item.end_position()),
    })
}
