//! ERD (Entity-Relationship Diagram) generation for Elm types.
//!
//! Generates Mermaid ERD syntax from Elm type definitions.

use std::collections::HashSet;
use tower_lsp::lsp_types::Url;

use super::{GlobalSymbol, Workspace};

// ============================================================================
// ERD Types
// ============================================================================

/// Represents an entity in the ERD (a record type alias)
#[derive(Debug, Clone)]
pub struct ErdEntity {
    /// The type name (e.g., "BackendModel")
    pub name: String,
    /// The module where this type is defined
    pub module: String,
    /// Fields with their type names for display (field_name, type_display)
    pub fields: Vec<(String, String)>,
}

/// Represents a relationship between two entities
#[derive(Debug, Clone)]
pub struct ErdRelationship {
    /// Source entity name
    pub from: String,
    /// Target entity name
    pub to: String,
    /// Field name that creates this relationship
    pub field_name: String,
    /// Cardinality of the relationship
    pub cardinality: ErdCardinality,
}

/// Cardinality of a relationship in the ERD
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ErdCardinality {
    /// Direct reference: ||--||
    OneToOne,
    /// List, Dict, Set, Array, etc.: ||--o{
    OneToMany,
    /// Maybe: ||--o|
    ZeroOrOne,
}

/// Result of ERD generation
#[derive(Debug)]
pub struct ErdResult {
    /// Root type name (e.g., "BackendModel") - excluded from diagram
    pub root_type: String,
    /// All entities (record type aliases) found
    pub entities: Vec<ErdEntity>,
    /// Relationships between entities
    pub relationships: Vec<ErdRelationship>,
}

/// What the walk of the types of an ERD has found so far
#[derive(Default)]
struct ErdWalk {
    /// The types walked already, qualified by their module
    visited: HashSet<String>,
    entities: Vec<ErdEntity>,
    relationships: Vec<ErdRelationship>,
}

impl ErdResult {
    /// Generate Mermaid ERD syntax
    pub fn to_mermaid(&self) -> String {
        let mut output = String::new();
        output.push_str("erDiagram\n");

        // Build set of entity names (excluding root type) and deduplicate
        let mut seen_entities: HashSet<&str> = HashSet::new();
        let mut unique_entities: Vec<&ErdEntity> = Vec::new();

        for entity in &self.entities {
            if entity.name == self.root_type {
                continue;
            }
            if !seen_entities.contains(entity.name.as_str()) {
                seen_entities.insert(&entity.name);
                unique_entities.push(entity);
            }
        }

        let entity_names: HashSet<&str> = seen_entities.clone();

        // Add entities with their fields (deduplicated, skip root type)
        for entity in &unique_entities {
            output.push_str(&format!("    {} {{\n", entity.name));
            for (field_name, field_type) in &entity.fields {
                let sanitized_type = Self::sanitize_type_name(field_type);
                output.push_str(&format!("        {} {}\n", sanitized_type, field_name));
            }
            output.push_str("    }\n");
        }

        // Add relationships only between actual entities (skip root type and scalar types)
        // Use a set to deduplicate relationships
        let mut seen_relationships: HashSet<String> = HashSet::new();

        for rel in &self.relationships {
            // Skip relationships from root type
            if rel.from == self.root_type {
                continue;
            }
            let sanitized_to = Self::sanitize_type_name(&rel.to);
            // Skip if target is empty or not an actual entity
            if sanitized_to.is_empty() || !entity_names.contains(sanitized_to.as_str()) {
                continue;
            }
            let cardinality_label = match rel.cardinality {
                ErdCardinality::OneToOne => "1:1",
                ErdCardinality::OneToMany => "1:N",
                ErdCardinality::ZeroOrOne => "1:0..1",
            };

            // Deduplicate by (from, to, field_name)
            let rel_key = format!("{}:{}:{}", rel.from, sanitized_to, rel.field_name);
            if seen_relationships.contains(&rel_key) {
                continue;
            }
            seen_relationships.insert(rel_key);

            output.push_str(&format!(
                "    {} ||--|| {} : \"{} {}\"\n",
                rel.from, sanitized_to, cardinality_label, rel.field_name
            ));
        }

        output
    }

    /// Sanitize type name for Mermaid display (use underscores)
    fn sanitize_type_name(type_name: &str) -> String {
        #[allow(clippy::double_ended_iterator_last)]
        let base = type_name.split('.').last().unwrap_or(type_name);
        base.chars()
            .filter_map(|c| match c {
                ' ' | ',' | '-' => Some('_'),
                '(' | ')' | '{' | '}' | ':' | '\n' | '\r' => None,
                _ => Some(c),
            })
            .collect()
    }
}

// ============================================================================
// ERD Generation Methods for Workspace
// ============================================================================

impl Workspace {
    /// Generate an ERD for a given type name
    pub fn generate_erd(&self, type_name: &str, file_uri: &Url) -> Result<ErdResult, String> {
        let mut walk = ErdWalk::default();
        if let Some(root) = self.erd_type(file_uri, type_name, true) {
            self.collect_erd_entities(root, &mut walk);
        }

        if walk.entities.is_empty() {
            return Err(format!(
                "Could not find type '{}' in module '{}'",
                type_name,
                self.get_module_name_from_uri(file_uri)
            ));
        }

        Ok(ErdResult {
            root_type: type_name.to_string(),
            entities: walk.entities,
            relationships: walk.relationships,
        })
    }

    /// The type that `written` names in the file at `from`, as its imports
    /// tell it. Where they do not, and `anywhere` holds, as for the entity of
    /// an `Id UserId`, which the file need not import, the type of the
    /// project of that name that has fields, the first by its module's name.
    fn erd_type(&self, from: &Url, written: &str, anywhere: bool) -> Option<&GlobalSymbol> {
        let (qualifier, name) = match written.rsplit_once('.') {
            Some((qualifier, name)) => (Some(qualifier), name),
            None => (None, written),
        };
        if self.is_erd_primitive_type(name) || self.is_erd_wrapper_type(name) {
            return None;
        }
        self.resolve_definition(from, qualifier, name).or_else(|| {
            if !anywhere {
                return None;
            }
            let mut candidates: Vec<&GlobalSymbol> = self.symbols.get(name)?.iter().collect();
            candidates.sort_by(|a, b| a.module_name.cmp(&b.module_name));
            candidates
                .into_iter()
                .find(|symbol| self.erd_fields(symbol).is_some())
        })
    }

    /// The fields of the record of a type: of a type alias of a record, or of
    /// the only variant of a custom type, `type Foo = Foo { ... }`
    fn erd_fields(&self, symbol: &GlobalSymbol) -> Option<Vec<(String, String)>> {
        let uri = symbol.definition_uri.as_str();
        let tree = self.type_checker.get_tree(uri)?;
        let source = self.type_checker.get_source(uri)?;
        self.find_type_fields_in_tree(tree, source, &symbol.name)
    }

    /// Recursively collect ERD entities and relationships
    fn collect_erd_entities(&self, symbol: &GlobalSymbol, walk: &mut ErdWalk) {
        if !walk
            .visited
            .insert(format!("{}.{}", symbol.module_name, symbol.name))
        {
            return;
        }
        if let Some(fields) = self.erd_fields(symbol) {
            walk.entities.push(ErdEntity {
                name: symbol.name.clone(),
                module: symbol.module_name.clone(),
                fields: fields.clone(),
            });
            for (field_name, field_type_str) in &fields {
                self.process_erd_field(symbol, field_name, field_type_str, walk);
            }
        }
    }

    /// Find fields for a type in a parsed tree - handles both type aliases and custom types with record constructors
    fn find_type_fields_in_tree(
        &self,
        tree: &tree_sitter::Tree,
        source: &str,
        type_name: &str,
    ) -> Option<Vec<(String, String)>> {
        let root = tree.root_node();
        let mut cursor = root.walk();

        for child in root.children(&mut cursor) {
            // Check type alias declarations: type alias Foo = { ... }
            if child.kind() == "type_alias_declaration" {
                let alias_name = child
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source.as_bytes()).ok());

                if alias_name == Some(type_name) {
                    if let Some(type_expr) = child.child_by_field_name("typeExpression") {
                        if let Some(record_type) = self.find_record_type_node_erd(type_expr) {
                            return Some(self.extract_record_fields_erd(record_type, source));
                        }
                    }
                }
            }

            // Check custom type declarations: type Foo = Foo { ... }
            if child.kind() == "type_declaration" {
                let custom_type_name = child
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source.as_bytes()).ok());

                if custom_type_name == Some(type_name) {
                    // Look for a single constructor with a record argument
                    if let Some(fields) = self.extract_custom_type_record_fields(child, source) {
                        return Some(fields);
                    }
                }
            }
        }

        None
    }

    /// Extract record fields from a custom type with a single constructor containing a record
    /// e.g., type Group = Group { ownerId : Id UserId, name : GroupName, ... }
    fn extract_custom_type_record_fields(
        &self,
        type_decl: tree_sitter::Node,
        source: &str,
    ) -> Option<Vec<(String, String)>> {
        let mut cursor = type_decl.walk();
        let mut variants: Vec<tree_sitter::Node> = Vec::new();

        // Collect all union variants
        for child in type_decl.children(&mut cursor) {
            if child.kind() == "union_variant" {
                variants.push(child);
            }
        }

        // Only process if there's exactly one variant (opaque type pattern)
        if variants.len() != 1 {
            return None;
        }

        let variant = variants[0];
        let mut variant_cursor = variant.walk();

        // Look for a record type in the variant's arguments
        for child in variant.children(&mut variant_cursor) {
            if child.kind() == "record_type" {
                return Some(self.extract_record_fields_erd(child, source));
            }
        }

        None
    }

    /// Find a record_type node within a type expression
    fn find_record_type_node_erd<'a>(
        &self,
        node: tree_sitter::Node<'a>,
    ) -> Option<tree_sitter::Node<'a>> {
        if node.kind() == "record_type" {
            return Some(node);
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if let Some(found) = self.find_record_type_node_erd(child) {
                return Some(found);
            }
        }
        None
    }

    /// Extract field names and types from a record_type node (ERD version)
    fn extract_record_fields_erd(
        &self,
        record_type: tree_sitter::Node,
        source: &str,
    ) -> Vec<(String, String)> {
        let mut fields = Vec::new();
        let mut cursor = record_type.walk();

        for child in record_type.children(&mut cursor) {
            if child.kind() == "field_type" {
                let field_name = child
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source.as_bytes()).ok())
                    .map(|s| s.to_string());

                let field_type = child
                    .child_by_field_name("typeExpression")
                    .and_then(|n| n.utf8_text(source.as_bytes()).ok())
                    .map(|s| s.to_string());

                if let (Some(name), Some(ty)) = (field_name, field_type) {
                    fields.push((name, ty));
                }
            }
        }

        fields
    }

    /// The relationship that a field of `parent` makes to the entity of its
    /// type, and that entity's own: an `Id XxxId` field refers to `Xxx`, and a
    /// field of a type other than a primitive or a wrapper to that type, as the
    /// imports of the module of `parent` tell it, where that type has fields
    fn process_erd_field(
        &self,
        parent: &GlobalSymbol,
        field_name: &str,
        field_type_str: &str,
        walk: &mut ErdWalk,
    ) {
        let (cardinality, inner_type) = self.detect_erd_cardinality(field_type_str);
        let (written, anywhere) = match self.extract_id_fk_target(&inner_type) {
            // The primary key of the entity, not a reference to another
            Some(target) if field_name == "id" && target == parent.name => return,
            Some(target) => (target, true),
            None => match self.extract_erd_entity_type(&inner_type) {
                Some(written) => (written, false),
                None => return,
            },
        };
        // A type without fields is no entity, and the diagram, which tells the
        // entities by their names, would draw the field to another of its name
        let Some(target) = self
            .erd_type(&parent.definition_uri, &written, anywhere)
            .filter(|target| self.erd_fields(target).is_some())
        else {
            return;
        };
        walk.relationships.push(ErdRelationship {
            from: parent.name.clone(),
            to: target.name.clone(),
            field_name: field_name.to_string(),
            cardinality,
        });
        self.collect_erd_entities(target, walk);
    }

    /// Extract FK target from "Id XxxId" pattern -> "Xxx"
    fn extract_id_fk_target(&self, type_str: &str) -> Option<String> {
        let trimmed = type_str.trim();

        // Handle parenthesized: "(Id XxxId)"
        let inner = if trimmed.starts_with('(') && trimmed.ends_with(')') {
            &trimmed[1..trimmed.len() - 1]
        } else {
            trimmed
        };

        // Match "Id XxxId" pattern (e.g., "Id UserId", "Id Id.BlogSectionId")
        let parts: Vec<&str> = inner.split_whitespace().collect();
        if parts.len() == 2 && parts[0] == "Id" {
            let phantom_type = parts[1];
            // Strip module prefix if present (e.g., "Id.BlogSectionId" -> "BlogSectionId")
            let phantom_type = phantom_type.rsplit('.').next().unwrap_or(phantom_type);
            // XxxId -> Xxx (strip "Id" suffix)
            if phantom_type.ends_with("Id") && phantom_type.len() > 2 {
                let entity_name = &phantom_type[..phantom_type.len() - 2];
                if entity_name.chars().next().is_some_and(|c| c.is_uppercase()) {
                    return Some(entity_name.to_string());
                }
            }
        }

        None
    }

    /// Detect cardinality from type string
    fn detect_erd_cardinality(&self, type_str: &str) -> (ErdCardinality, String) {
        let trimmed = type_str.trim();

        // One-to-many containers
        let one_to_many_prefixes = [
            "List ",
            "Array ",
            "Set ",
            "SeqSet ",
            "Dict ",
            "SeqDict ",
            "AssocList.Dict ",
            "AssocSet.Set ",
            "BiDict ",
            "BiDict.Assoc ",
            "BiDict.Assoc2 ",
            "Cache ",
            "List.Nonempty.Nonempty ",
            "Nonempty ",
        ];

        for prefix in &one_to_many_prefixes {
            if let Some(inner) = trimmed.strip_prefix(prefix) {
                return (
                    ErdCardinality::OneToMany,
                    self.extract_last_type_param(inner),
                );
            }
        }

        // Handle parenthesized container types like "SeqDict (Id GroupId) Group"
        let paren_containers = ["SeqDict", "Dict", "AssocList.Dict", "BiDict", "Cache"];
        for container in &paren_containers {
            if trimmed.starts_with(container) && trimmed.len() > container.len() {
                let rest = trimmed[container.len()..].trim();
                if rest.starts_with('(') {
                    // This is Dict/SeqDict with parenthesized key type
                    return (
                        ErdCardinality::OneToMany,
                        self.extract_last_type_param(rest),
                    );
                }
            }
        }

        // Zero-or-one (Maybe)
        if let Some(inner) = trimmed.strip_prefix("Maybe ") {
            return (ErdCardinality::ZeroOrOne, inner.trim().to_string());
        }

        // Direct reference
        (ErdCardinality::OneToOne, trimmed.to_string())
    }

    /// Extract the last type parameter (for Dict-like types, this is the value type)
    fn extract_last_type_param(&self, type_str: &str) -> String {
        let trimmed = type_str.trim();

        // Handle balanced parentheses to find the last type
        let mut paren_depth: i32 = 0;
        let mut last_space_at_depth_0 = None;

        for (i, c) in trimmed.char_indices() {
            match c {
                '(' => paren_depth += 1,
                ')' => paren_depth = paren_depth.saturating_sub(1),
                ' ' if paren_depth == 0 => last_space_at_depth_0 = Some(i),
                _ => {}
            }
        }

        if let Some(pos) = last_space_at_depth_0 {
            return trimmed[pos + 1..].to_string();
        }

        // No space found at depth 0, return as-is (might be parenthesized)
        if trimmed.starts_with('(') && trimmed.ends_with(')') {
            return trimmed[1..trimmed.len() - 1].to_string();
        }

        trimmed.to_string()
    }

    /// The name of the type that a type expression applies, as it is written:
    /// `Group.Event` of `(Group.Event)` or of `Group.Event String`
    fn extract_erd_entity_type(&self, type_str: &str) -> Option<String> {
        let trimmed = type_str.trim();

        // Handle parenthesized types
        if trimmed.starts_with('(') && trimmed.ends_with(')') {
            return self.extract_erd_entity_type(&trimmed[1..trimmed.len() - 1]);
        }

        // Get the first identifier (type name)
        let first_word = trimmed.split_whitespace().next()?;

        // A qualified name, as "Group.Event", keeps its qualifier
        let type_name = first_word.rsplit('.').next()?;

        // Must start with uppercase (Elm type convention)
        if type_name.chars().next()?.is_uppercase() {
            Some(first_word.to_string())
        } else {
            None
        }
    }

    /// Check if a type is a primitive (shouldn't be an entity)
    fn is_erd_primitive_type(&self, type_name: &str) -> bool {
        matches!(
            type_name,
            "String"
                | "Int"
                | "Float"
                | "Bool"
                | "Char"
                | "Posix"
                | "Zone"
                | "Time"
                | "Key"
                | "Url"
                | "ClientId"
                | "SessionId"
                | "Cmd"
                | "Sub"
                | "Task"
                | "Json"
                | "Value"
                | "Decoder"
                | "Encoder"
                | "Never"
                | "Order"
                | "Quantity"
                | "Pixels"
                | "Result"
                | "Http"
                | "Error"
        )
    }

    /// Check if a type is a wrapper type (Id, Name, etc.)
    fn is_erd_wrapper_type(&self, type_name: &str) -> bool {
        matches!(
            type_name,
            "Id" | "Name"
                | "Description"
                | "EmailAddress"
                | "GroupName"
                | "ProfileImage"
                | "Address"
                | "EventName"
                | "Link"
                | "MaxAttendees"
                | "Untrusted"
        )
    }
}
