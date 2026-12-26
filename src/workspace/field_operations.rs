//! Field operations for the Elm workspace.
//!
//! Contains functions for renaming and removing fields and finding their
//! uses across the workspace. Which record a use belongs to comes from the
//! type inference of `field_inference`.

use std::collections::HashMap;
use std::path::PathBuf;
use tower_lsp::lsp_types::*;

use crate::elm_scan::{scan_elm_decls, DeclSpan};
use crate::field_inference::{
    expected_kinds_for, field_definition, field_name_at, field_references, parse_decl_span,
    remove_field, rename_field, DeclCtx, DeclTree, FieldEdit, FieldRemoval, SourceModule,
};
use crate::parser::range_of;

use super::{FieldUsage, FieldUsageType, Workspace};

impl Workspace {
    /// Prepare to remove a field: the alias, the field, all the fields of the
    /// alias and the uses that the removal changes. `None` where no field of
    /// a type alias stands at the position, and an error that says why where
    /// the removal is not possible.
    #[allow(clippy::type_complexity)]
    pub fn prepare_remove_field(
        &self,
        uri: &Url,
        line: u32,
        character: u32,
    ) -> Option<Result<(String, String, Vec<String>, Vec<FieldUsage>), String>> {
        let (tree, content) = self.parse_uri(uri.as_str())?;
        let point = tree_sitter::Point::new(line as usize, character as usize);
        let node = tree.root_node().descendant_for_point_range(point, point)?;
        let field_name = field_name_at(node, &content)?.to_string();
        let mut alias = node;
        while alias.kind() != "type_alias_declaration" {
            alias = alias.parent()?;
        }
        let type_alias_name = content[alias.child_by_field_name("name")?.byte_range()].to_string();
        let mut all_fields = Vec::new();
        collect_fields(alias, &content, &mut all_fields);
        if let Some(variable) = type_variable_left_unused(node, &content) {
            return Some(Err(format!(
                "Removing the field `{}` is not possible: it is the only field of {} at {}:{}:{} that uses the type variable `{}`, and the compiler does not let an alias keep a type variable that it does not use. Nothing was changed.",
                field_name,
                type_alias_name,
                uri.to_file_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|_| uri.to_string()),
                line + 1,
                character + 1,
                variable
            )));
        }

        let removal = self.with_project_modules(|modules, dirs| {
            remove_field(
                modules,
                dirs,
                Some(&self.package_cache),
                Some(&self.tree_cache),
                uri.as_str(),
                point,
            )
        })?;
        Some(removal.and_then(|removal| {
            let usages = self.removal_usages(&field_name, &removal)?;
            Ok((type_alias_name, field_name, all_fields, usages))
        }))
    }

    /// What removing the field does at each of its uses. Refuses if any
    /// inferred occurrence cannot be mapped cleanly to a valid removal edit.
    fn removal_usages(
        &self,
        field_name: &str,
        removal: &FieldRemoval,
    ) -> Result<Vec<FieldUsage>, String> {
        #[derive(Clone, Copy)]
        enum ItemKind {
            Field,
            Bound,
            Constructor(usize),
        }
        type RemovalItem<'a> = (usize, ItemKind, &'a FieldEdit);

        let todo = format!("(Debug.todo \"FIXME: Field Removal: {}\")", field_name);
        let mut by_uri: HashMap<&str, Vec<RemovalItem<'_>>> = HashMap::new();
        let mut seq = 0usize;
        for edit in &removal.fields {
            by_uri
                .entry(edit.uri.as_str())
                .or_default()
                .push((seq, ItemKind::Field, edit));
            seq += 1;
        }
        for edit in &removal.bound {
            by_uri
                .entry(edit.uri.as_str())
                .or_default()
                .push((seq, ItemKind::Bound, edit));
            seq += 1;
        }
        if let Some(at) = removal
            .constructor_fields
            .iter()
            .position(|name| name == field_name)
        {
            for edit in &removal.constructor_calls {
                by_uri
                    .entry(edit.uri.as_str())
                    .or_default()
                    .push((seq, ItemKind::Constructor(at), edit));
                seq += 1;
            }
        }
        let mut groups: Vec<(&str, Vec<RemovalItem<'_>>)> = by_uri.into_iter().collect();
        groups.sort_by_key(|(uri, _)| *uri);

        struct PreparedFile<'a> {
            uri: &'a str,
            items: Vec<RemovalItem<'a>>,
            source: Option<std::sync::Arc<str>>,
            cached_tree: Option<std::sync::Arc<tree_sitter::Tree>>,
        }

        // Fetch source arcs and any already-cached syntax trees in a single lock
        // before entering parallel workers (avoiding mutex contention).
        let prepared: Vec<PreparedFile<'_>> = {
            let mut cache = self.tree_cache.lock().ok();
            groups
                .into_iter()
                .map(|(uri, items)| {
                    let source = self.source_arc(uri);
                    let cached_tree = match (cache.as_deref_mut(), source.as_ref()) {
                        (Some(c), Some(arc)) => c.get(uri, arc),
                        _ => None,
                    };
                    PreparedFile {
                        uri,
                        items,
                        source,
                        cached_tree,
                    }
                })
                .collect()
        };

        let build_usage = |root: tree_sitter::Node<'_>,
                           slice_source: &str,
                           full_source: &str,
                           ctx: Option<DeclCtx<'_>>,
                           kind: ItemKind,
                           edit: &FieldEdit|
         -> Option<FieldUsage> {
            let start = match ctx {
                Some(c) => c.point_for(edit.range.start)?,
                None => tree_sitter::Point::new(
                    edit.range.start.line as usize,
                    edit.range.start.character as usize,
                ),
            };
            let to_range = |from: tree_sitter::Point, to: tree_sitter::Point| match ctx {
                Some(c) => c.translate_points(from, to),
                None => Range {
                    start: Position::new(from.row as u32, from.column as u32),
                    end: Position::new(to.row as u32, to.column as u32),
                },
            };
            let node = root.descendant_for_point_range(start, start)?;
            if node.has_error() {
                return None;
            }
            match kind {
                ItemKind::Bound => {
                    if node.parent().is_some_and(|p| p.has_error()) {
                        return None;
                    }
                    Some(FieldUsage {
                        uri: edit.uri.clone(),
                        usage_type: FieldUsageType::PatternVariable,
                        range: edit.range,
                        replacement: todo.clone(),
                    })
                }
                ItemKind::Field => {
                    let (usage_type, range, replacement) =
                        removal_at(node, slice_source, field_name, &to_range)?;
                    Some(FieldUsage {
                        uri: edit.uri.clone(),
                        usage_type,
                        range,
                        replacement,
                    })
                }
                ItemKind::Constructor(at) => {
                    let constructor = std::iter::successors(Some(node), |n| n.parent())
                        .find(|n| n.kind() == "value_expr")?;
                    if constructor.has_error() {
                        return None;
                    }
                    let call = constructor.parent().filter(|call| {
                        call.kind() == "function_call_expr"
                            && call.child_by_field_name("target") == Some(constructor)
                    });
                    if call.is_some_and(|c| c.has_error()) {
                        return None;
                    }
                    let arguments: Vec<tree_sitter::Node> = call
                        .map(|call| {
                            let mut cursor = call.walk();
                            call.children_by_field_name("arg", &mut cursor).collect()
                        })
                        .unwrap_or_default();
                    let (range, replacement) = match arguments.get(at) {
                        Some(argument) => {
                            let before = at.checked_sub(1).map_or(constructor, |i| arguments[i]);
                            (
                                to_range(before.end_position(), argument.end_position()),
                                String::new(),
                            )
                        }
                        None => (
                            to_range(constructor.start_position(), constructor.end_position()),
                            leaving_argument(
                                &slice_source[constructor.byte_range()],
                                &removal.constructor_fields[..at],
                                full_source,
                            ),
                        ),
                    };
                    Some(FieldUsage {
                        uri: edit.uri.clone(),
                        usage_type: FieldUsageType::ConstructorUse,
                        range,
                        replacement,
                    })
                }
            }
        };

        let per_file = crate::parallel::in_parallel(
            &prepared,
            |PreparedFile {
                 uri,
                 items,
                 source,
                 cached_tree,
             }|
             -> Result<Vec<(usize, FieldUsage)>, String> {
                let Some(source) = source.as_ref() else {
                    return Err(format!(
                        "Removing the field `{}` is not possible: the server could not read {}. Nothing was changed.",
                        field_name, uri
                    ));
                };
                let tree = match cached_tree {
                    Some(t) => Some(std::sync::Arc::clone(t)),
                    None => self.parser.parse(source).map(std::sync::Arc::new),
                };
                let Some(tree) = tree else {
                    return Err(format!(
                        "Removing the field `{}` is not possible: the server could not parse {}. Nothing was changed.",
                        field_name, uri
                    ));
                };
                let source = source.as_ref();
                let root = tree.root_node();
                let whole_file_has_error = root.has_error();
                let scanned = if whole_file_has_error {
                    scan_elm_decls(source)
                } else {
                    None
                };
                // Parse each affected declaration slice at most once per file so
                // many occurrences in one declaration stay O(N) instead of O(N^2).
                let mut slice_cache: HashMap<usize, Option<(DeclTree, DeclSpan)>> = HashMap::new();
                let mut out = Vec::with_capacity(items.len());
                for (idx, kind, edit) in items {
                    let usage = if !whole_file_has_error {
                        build_usage(root, source, source, None, *kind, edit)
                    } else {
                        let byte = position_to_byte(source, edit.range.start);
                        let entry = scanned.as_ref().and_then(|decls| {
                            let byte = byte?;
                            decls.entries.iter().find(|e| {
                                e.span.start_byte <= byte && byte <= e.span.end_byte
                            })
                        });
                        match entry {
                            Some(entry) => {
                                let cached = slice_cache
                                    .entry(entry.span.start_byte)
                                    .or_insert_with(|| {
                                        let (decl_tree, is_clean) = parse_decl_span(
                                            source,
                                            entry.span,
                                            expected_kinds_for(entry.kind),
                                        )?;
                                        is_clean.then_some((decl_tree, entry.span))
                                    });
                                cached.as_ref().and_then(|(decl_tree, span)| {
                                    let ctx = decl_tree.ctx(source, *span);
                                    build_usage(
                                        decl_tree.root_node(),
                                        ctx.source,
                                        source,
                                        Some(ctx),
                                        *kind,
                                        edit,
                                    )
                                })
                            }
                            None => build_usage(root, source, source, None, *kind, edit),
                        }
                    };
                    let Some(usage) = usage else {
                        let place = Url::parse(&edit.uri)
                            .ok()
                            .and_then(|u| u.to_file_path().ok())
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| edit.uri.clone());
                        return Err(format!(
                            "Removing the field `{}` is not possible: the server could not safely build a removal edit at {}:{}:{}. Nothing was changed.",
                            field_name,
                            place,
                            edit.range.start.line + 1,
                            edit.range.start.character + 1
                        ));
                    };
                    out.push((*idx, usage));
                }
                Ok(out)
            },
        );

        let mut indexed: Vec<(usize, FieldUsage)> = Vec::new();
        for res in per_file {
            indexed.extend(res?);
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, u)| u).collect())
    }

    /// The edits that remove a field from a type alias, from the uses that
    /// `prepare_remove_field` found, and what they do in words
    pub fn remove_field(
        type_name: &str,
        field_name: &str,
        total_fields: usize,
        usages: &[FieldUsage],
    ) -> Result<(String, HashMap<Url, Vec<TextEdit>>), String> {
        if total_fields <= 1 {
            return Err("Cannot remove the only field from a type alias".to_string());
        }

        let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
        let mut counts: HashMap<FieldUsageType, usize> = HashMap::new();
        // A use inside the stretch that another one removes goes with it,
        // as the access in `{ r | name = r.name ++ "!" }`
        let inside = inside_another(usages);
        for (usage, inside) in usages.iter().zip(inside) {
            let Ok(url) = Url::parse(&usage.uri) else {
                continue;
            };
            if !inside {
                *counts.entry(usage.usage_type).or_default() += 1;
                changes
                    .entry(url)
                    .or_default()
                    .push(TextEdit::new(usage.range, usage.replacement.clone()));
            }
        }
        Self::sort_edits_reverse(&mut changes);

        let count = |usage_type| counts.get(&usage_type).copied().unwrap_or(0);
        let mut parts = vec![format!(
            "Removed field '{}' from '{}'",
            field_name, type_name
        )];
        for (usage_type, what) in [
            (
                FieldUsageType::FieldAccess,
                "replaced {} field access(es) with Debug.todo",
            ),
            (
                FieldUsageType::FieldAccessor,
                "replaced {} field accessor(s) with Debug.todo",
            ),
            (
                FieldUsageType::PatternVariable,
                "replaced {} use(s) of the variable that a record pattern binds with Debug.todo",
            ),
            (
                FieldUsageType::RecordPattern,
                "removed from {} record pattern(s)",
            ),
            (
                FieldUsageType::RecordLiteral,
                "removed from {} record literal(s)",
            ),
            (
                FieldUsageType::RecordUpdate,
                "removed from {} record update(s)",
            ),
        ] {
            if count(usage_type) > 0 {
                parts.push(what.replace("{}", &count(usage_type).to_string()));
            }
        }
        if count(FieldUsageType::ConstructorUse) > 0 {
            parts.push(format!(
                "took the field's argument out of {} use(s) of the {} constructor",
                count(FieldUsageType::ConstructorUse),
                type_name
            ));
        }

        Ok((parts.join(", "), changes))
    }

    /// The field that the identifier at `position` names, with its range. It
    /// says what stands there and nothing about the record it belongs to.
    pub fn field_name_at_position(&self, uri: &Url, position: Position) -> Option<(String, Range)> {
        let (tree, source) = self.parse_uri(uri.as_str())?;
        let point = tree_sitter::Point::new(position.line as usize, position.character as usize);
        let node = tree.root_node().descendant_for_point_range(point, point)?;
        let name = field_name_at(node, &source)?;
        Some((name.to_string(), range_of(node)))
    }

    /// The directories of the packages that elm.json names, as the cache of
    /// the compiler that builds the project holds them now. A build after the
    /// server started can have brought them, so they are looked for at each call.
    fn package_dirs(&self) -> Vec<PathBuf> {
        let json = self.elm_json();
        let caches = Self::package_caches(&json);
        let mut dirs = Vec::new();
        for section in ["dependencies", "test-dependencies"] {
            let Some(listed) = json.get(section) else {
                continue;
            };
            // An application lists direct and indirect ones, a package one list of ranges
            let groups: Vec<&serde_json::Value> =
                match (listed.get("direct"), listed.get("indirect")) {
                    (None, None) => vec![listed],
                    (direct, indirect) => direct.into_iter().chain(indirect).collect(),
                };
            for (name, version) in groups.iter().filter_map(|g| g.as_object()).flatten() {
                dirs.extend(super::package_in(
                    &caches,
                    name,
                    version.as_str().unwrap_or(""),
                ));
            }
        }
        dirs.sort();
        dirs.dedup();
        dirs
    }

    /// The project's modules as the index holds them and the directories of
    /// its packages, which the field inference reads
    fn with_project_modules<T>(&self, run: impl FnOnce(&[SourceModule], &[PathBuf]) -> T) -> T {
        let uris: Vec<String> = self
            .iter_non_evergreen_modules()
            .map(|(_module, module_uri)| module_uri.to_string())
            .collect();
        let modules: Vec<SourceModule> = uris
            .iter()
            .filter_map(|uri| {
                let source = self.sources.get(uri)?;
                Some(SourceModule {
                    uri,
                    source: source.as_ref(),
                    source_arc: Some(source),
                    tree: None,
                })
            })
            .collect();
        run(&modules, &self.package_dirs())
    }

    /// The edits that rename the field at `position` to `new_name`, found by
    /// type inference over the project. `None` where no field stands there,
    /// and an error that says why where the rename is not possible.
    pub fn rename_field_at(
        &self,
        uri: &Url,
        position: Position,
        new_name: &str,
    ) -> Option<Result<Vec<Location>, String>> {
        let point = tree_sitter::Point::new(position.line as usize, position.character as usize);
        let plan = self.with_project_modules(|modules, dirs| {
            rename_field(
                modules,
                dirs,
                Some(&self.package_cache),
                Some(&self.tree_cache),
                uri.as_str(),
                point,
                new_name,
            )
        })?;
        Some(plan.map(locations))
    }

    /// The places that name the field at `position` for the same record, as
    /// a rename of it changes them, found by type inference over the project.
    /// `None` where no field stands there, and an error that says why where
    /// the server cannot tell them.
    pub fn field_references_at(
        &self,
        uri: &Url,
        position: Position,
    ) -> Option<Result<Vec<Location>, String>> {
        let point = tree_sitter::Point::new(position.line as usize, position.character as usize);
        let found = self.with_project_modules(|modules, dirs| {
            field_references(
                modules,
                dirs,
                Some(&self.package_cache),
                Some(&self.tree_cache),
                uri.as_str(),
                point,
            )
        })?;
        Some(found.map(locations))
    }

    /// The field of a record type that declares the field at `position`, found
    /// by type inference over every file of the index, an Evergreen snapshot
    /// that was opened among them. `None` where the server cannot tell it.
    pub fn field_definition_at(&self, uri: &Url, position: Position) -> Option<Location> {
        let modules: Vec<SourceModule> = self
            .sources
            .iter()
            .map(|(uri, source)| SourceModule {
                uri,
                source: source.as_ref(),
                source_arc: Some(source),
                tree: None,
            })
            .collect();
        let point = tree_sitter::Point::new(position.line as usize, position.character as usize);
        let found = field_definition(
            &modules,
            &self.package_dirs(),
            Some(&self.package_cache),
            Some(&self.tree_cache),
            uri.as_str(),
            point,
        )?;
        Some(Location::new(Url::parse(&found.uri).ok()?, found.range))
    }
}

fn locations(edits: Vec<FieldEdit>) -> Vec<Location> {
    edits
        .into_iter()
        .filter_map(|edit| Some(Location::new(Url::parse(&edit.uri).ok()?, edit.range)))
        .collect()
}

/// The names of all the fields in a record type, those of the records in it among them
fn collect_fields(node: tree_sitter::Node, source: &str, fields: &mut Vec<String>) {
    if node.kind() == "field_type" {
        if let Some(name) = node.child_by_field_name("name") {
            fields.push(source[name.byte_range()].to_string());
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_fields(child, source, fields);
    }
}

/// The type variable of the type alias around the field at the identifier
/// `node` that no part of the alias uses but this field, if there is one
fn type_variable_left_unused(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut field = node;
    while field.kind() != "field_type" {
        field = field.parent()?;
    }
    let mut alias = field;
    while alias.kind() != "type_alias_declaration" {
        alias = alias.parent()?;
    }
    let mut used: Vec<&str> = Vec::new();
    let mut stack = vec![alias.child_by_field_name("typeExpression")?];
    while let Some(next) = stack.pop() {
        if next.id() == field.id() {
            continue;
        }
        // The base of an extensible record, `a` in `{ a | name : String }`, uses its variable too
        if matches!(next.kind(), "type_variable" | "record_base_identifier") {
            used.push(&source[next.byte_range()]);
        }
        let mut cursor = next.walk();
        stack.extend(next.children(&mut cursor));
    }
    let mut cursor = alias.walk();
    let params: Vec<&str> = alias
        .children_by_field_name("typeVariable", &mut cursor)
        .map(|param| &source[param.byte_range()])
        .collect();
    params
        .into_iter()
        .find(|param| !used.contains(param))
        .map(str::to_string)
}

/// For each use, whether another range of its file holds it. In the order of
/// their starts, and of their ends backwards where they start together, a
/// range lies within another exactly where one before it that is not the same
/// range ends at its end or after.
fn inside_another(usages: &[FieldUsage]) -> Vec<bool> {
    let key = |p: &Position| (p.line, p.character);
    let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, usage) in usages.iter().enumerate() {
        by_file.entry(&usage.uri).or_default().push(index);
    }
    let mut inside = vec![false; usages.len()];
    for indices in by_file.values_mut() {
        indices.sort_by_key(|&i| {
            let range = &usages[i].range;
            (key(&range.start), std::cmp::Reverse(key(&range.end)))
        });
        let mut furthest_end = None;
        for same in indices.chunk_by(|a, b| usages[*a].range == usages[*b].range) {
            let end = key(&usages[same[0]].range.end);
            for &i in same {
                inside[i] = furthest_end.is_some_and(|furthest| furthest >= end);
            }
            furthest_end = furthest_end.max(Some(end));
        }
    }
    inside
}

/// A function that takes the arguments of the record constructor `constructor`
/// up to the removed field's, then that one, which it discards:
/// `(\_ -> Sketch)` or `(\document _ -> Sketch document)`.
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

/// Whether `content` holds `name` other than as part of a longer identifier or
/// behind a dot (`.name`, `record.name`, `Module.name`), which no lambda variable shadows.
fn holds_name(content: &str, name: &str) -> bool {
    let in_name = |c: char| c.is_alphanumeric() || c == '_';
    content.match_indices(name).any(|(at, _)| {
        let before = content[..at].chars().next_back();
        let after = content[at + name.len()..].chars().next();
        !before.is_some_and(|c| in_name(c) || c == '.') && !after.is_some_and(in_name)
    })
}

/// Byte offset of a `(line, column)` position (tree-sitter byte-column units) in `source`.
fn position_to_byte(source: &str, pos: Position) -> Option<usize> {
    let mut line = 0u32;
    let mut offset = 0usize;
    let bytes = source.as_bytes();
    while line < pos.line {
        let next = bytes[offset..].iter().position(|&b| b == b'\n')?;
        offset += next + 1;
        line += 1;
    }
    let byte = offset + pos.character as usize;
    (byte <= source.len()).then_some(byte)
}

/// What removing the field does at the identifier `node`: the kind of use,
/// the stretch to replace and the text that takes its place. An access and
/// an accessor give way to `Debug.todo`, and in a record type, expression or
/// pattern the field goes with the separator next to it.
fn removal_at(
    node: tree_sitter::Node,
    source: &str,
    field_name: &str,
    to_range: &dyn Fn(tree_sitter::Point, tree_sitter::Point) -> Range,
) -> Option<(FieldUsageType, Range, String)> {
    let parent = node.parent()?;
    if parent.has_error() {
        return None;
    }
    match parent.kind() {
        "field_access_expr" => Some((
            FieldUsageType::FieldAccess,
            to_range(parent.start_position(), parent.end_position()),
            format!("(Debug.todo \"FIXME: Field Removal: {}\")", field_name),
        )),
        "field_accessor_function_expr" => Some((
            FieldUsageType::FieldAccessor,
            to_range(parent.start_position(), parent.end_position()),
            format!(
                "(\\_ -> Debug.todo \"FIXME: Field Removal: {}\")",
                field_name
            ),
        )),
        "field_type" => removal_from_list(
            parent,
            "record_type",
            FieldUsageType::Definition,
            source,
            to_range,
        ),
        "field" => {
            let container = parent.parent()?;
            if container.kind() != "record_expr" || container.has_error() {
                return None;
            }
            let is_update = container.child_by_field_name("baseRecord").is_some();
            let usage_type = if is_update {
                FieldUsageType::RecordUpdate
            } else {
                FieldUsageType::RecordLiteral
            };
            removal_from_list(parent, "record_expr", usage_type, source, to_range)
        }
        "lower_pattern" => removal_from_list(
            parent,
            "record_pattern",
            FieldUsageType::RecordPattern,
            source,
            to_range,
        ),
        _ => None,
    }
}

/// The removal of `item` from the record type, expression or pattern that
/// lists it. With the next item it takes the separator after it, the last
/// one takes the separator before it, so that one per line and all on one
/// line both stay well formed. The only item takes the record with it: an
/// extensible record type and a record update leave their base, a pattern
/// leaves `_`, and a record type or expression leaves `{}`.
fn removal_from_list(
    item: tree_sitter::Node,
    expected_container: &str,
    usage_type: FieldUsageType,
    source: &str,
    to_range: &dyn Fn(tree_sitter::Point, tree_sitter::Point) -> Range,
) -> Option<(FieldUsageType, Range, String)> {
    let container = item.parent()?;
    if container.kind() != expected_container || container.has_error() {
        return None;
    }
    let mut cursor = container.walk();
    let items: Vec<tree_sitter::Node> = container
        .named_children(&mut cursor)
        .filter(|child| child.kind() == item.kind())
        .collect();
    let index = items.iter().position(|other| other.id() == item.id())?;
    if let Some(next) = items.get(index + 1) {
        return Some((
            usage_type,
            to_range(item.start_position(), next.start_position()),
            String::new(),
        ));
    }
    if index > 0 {
        return Some((
            usage_type,
            to_range(items[index - 1].end_position(), item.end_position()),
            String::new(),
        ));
    }
    let replacement = match container.child_by_field_name("baseRecord") {
        Some(base) => source[base.byte_range()].to_string(),
        None if usage_type == FieldUsageType::RecordPattern => "_".to_string(),
        None => "{}".to_string(),
    };
    Some((
        usage_type,
        to_range(container.start_position(), container.end_position()),
        replacement,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_use_is_inside_another_where_another_range_of_its_file_holds_it() {
        use super::{inside_another, FieldUsage, FieldUsageType};
        use tower_lsp::lsp_types::{Position, Range};
        // Ranges that start and end on few places, so that many are the same,
        // share a start or an end, or hold one another, in two files
        let mut seed: u32 = 7;
        let mut next = |below: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % below
        };
        let usages: Vec<FieldUsage> = (0..400)
            .map(|_| {
                let start = Position::new(next(4), next(6));
                let length = next(12);
                let end = Position::new(
                    start.line + length / 6,
                    if length / 6 == 0 {
                        start.character + length % 6
                    } else {
                        length % 6
                    },
                );
                FieldUsage {
                    uri: format!("file:///{}.elm", next(2)),
                    usage_type: FieldUsageType::FieldAccess,
                    range: Range::new(start, end),
                    replacement: String::new(),
                }
            })
            .collect();
        // What each use was told by a look at every other one
        let key = |p: &Position| (p.line, p.character);
        let one_by_one: Vec<bool> = usages
            .iter()
            .map(|usage| {
                usages.iter().any(|other| {
                    other.uri == usage.uri
                        && other.range != usage.range
                        && key(&other.range.start) <= key(&usage.range.start)
                        && key(&usage.range.end) <= key(&other.range.end)
                })
            })
            .collect();
        assert!(one_by_one.iter().any(|inside| *inside));
        assert!(one_by_one.iter().any(|inside| !*inside));
        assert_eq!(inside_another(&usages), one_by_one);
    }

    use super::super::test_support::{project, uri_of};
    use super::*;

    const TYPES: &str = "module Types exposing (Account, Login, Shape(..))


type alias Account =
    { title : String }


type alias Login =
    { account : Account, token : String }


type Shape
    = Box { width : Int }
";

    const MAIN: &str = "module Main exposing (..)

import Types exposing (Account, Login, Shape(..))


type alias Draft =
    { title : String }


title =
    \"a namesake\"


own : Draft -> String
own draft =
    draft.title -- own


chained : Login -> String
chained login =
    login.account.title -- chained


lambda : List Login -> List String
lambda logins =
    List.map (\\one -> chained one ++ one.token) logins -- lambda


pattern { account } =
    account.title ++ chained { account = account, token = \"\" } -- pattern


variant shape =
    case shape of
        Box inner ->
            inner.width -- variant


extensible : { a | size : Int } -> Int
extensible record =
    record.size -- extensible


both : Login -> Draft -> List { title : String }
both login draft =
    [ login.account, draft ]


missing record =
    record.title -- missing
";

    #[test]
    fn a_field_is_defined_in_the_record_type_of_the_value() {
        let (dir, workspace) = project(&[("Types.elm", TYPES), ("Main.elm", MAIN)]);
        let main = uri_of(&dir, "Main.elm");
        // Of the last use of the field on the line with this comment
        let place = |field: &str, comment: &str| {
            let comment = format!("-- {comment}");
            let row = MAIN.lines().position(|line| line.ends_with(&comment));
            let line = MAIN.lines().nth(row.unwrap()).unwrap();
            let column = line.rfind(&format!(".{field}")).unwrap() + 1;
            Position::new(row.unwrap() as u32, column as u32)
        };
        for (field, comment, module, expected) in [
            ("title", "own", "Main", "title : String }"),
            ("account", "chained", "Types", "account : Account, token"),
            ("title", "chained", "Types", "title : String }"),
            ("token", "lambda", "Types", "token : String }"),
            ("title", "pattern", "Types", "title : String }"),
            ("width", "variant", "Types", "width : Int }"),
            ("size", "extensible", "Main", "size : Int } -> Int"),
        ] {
            let found = workspace
                .field_definition_at(&main, place(field, comment))
                .unwrap();
            assert_eq!(found.uri, uri_of(&dir, &format!("{module}.elm")));
            let source = if module == "Main" { MAIN } else { TYPES };
            let start = found.range.start;
            let line = source.lines().nth(start.line as usize).unwrap();
            assert!(line[start.character as usize..].starts_with(expected));
        }

        let unknown = workspace.field_definition_at(&main, place("title", "missing"));
        assert_eq!(unknown, None);

        // `both` puts an account and a draft in one list, so a rename takes
        // their titles for one field. Each use above has its own definition.
        let shared = workspace.rename_field_at(&main, place("title", "own"), "heading");
        assert!(shared.unwrap().is_err());
    }

    fn apply_edits(source: &str, edits: &[TextEdit]) -> String {
        let mut lines: Vec<String> = source.split('\n').map(str::to_string).collect();
        for edit in edits {
            let sl = edit.range.start.line as usize;
            let sc = edit.range.start.character as usize;
            let el = edit.range.end.line as usize;
            let ec = edit.range.end.character as usize;
            let prefix = lines[sl][..sc].to_string();
            let suffix = lines[el][ec..].to_string();
            let replaced = format!("{prefix}{}{suffix}", edit.new_text);
            lines.splice(sl..=el, replaced.split('\n').map(str::to_string));
        }
        lines.join("\n")
    }

    #[test]
    fn removing_a_field_updates_record_constructor_calls_and_values() {
        let account = "module Account exposing (Account)


type alias Account =
    { title : String
    , owner : String
    }
";
        let main = "module Main exposing (direct, nested, mapped, second)

import Account exposing (Account)


direct : Account
direct =
    Account.Account \"Savings\" \"Ada\"


nested : Account -> Account
nested a =
    Account a.title \"Bob\"


mapped : (String -> String -> Account) -> Account
mapped f =
    f \"x\" \"y\"


second : Account
second =
    mapped Account
";
        let (dir, workspace) = project(&[("Account.elm", account), ("Main.elm", main)]);
        let account_uri = uri_of(&dir, "Account.elm");
        let main_uri = uri_of(&dir, "Main.elm");

        // Remove first field `title` (line 4, col 6)
        let (type_name, field_name, all_fields, usages) = workspace
            .prepare_remove_field(&account_uri, 4, 6)
            .unwrap()
            .unwrap();
        let (msg, changes) =
            Workspace::remove_field(&type_name, &field_name, all_fields.len(), &usages).unwrap();
        assert!(msg.contains("3 use(s) of the Account constructor"), "{msg}");
        let main_after = apply_edits(main, changes.get(&main_uri).unwrap());
        assert!(main_after.contains("Account.Account \"Ada\""), "{main_after}");
        assert!(main_after.contains("Account \"Bob\""), "{main_after}");
        assert!(main_after.contains("mapped (\\_ -> Account)"), "{main_after}");

        // Remove second field `owner` (line 5, col 6), testing bare value wrapper + no shadowing
        let main_shadow = "module Main exposing (make)

import Account exposing (Account)


title : String
title =
    \"taken\"


make : (String -> String -> Account) -> Account
make f =
    f title \"Ada\"


useIt : Account
useIt =
    make Account
";
        let (dir2, ws2) = project(&[("Account.elm", account), ("Main.elm", main_shadow)]);
        let acc2 = uri_of(&dir2, "Account.elm");
        let main2 = uri_of(&dir2, "Main.elm");
        let (tn, fn_, af, us) = ws2.prepare_remove_field(&acc2, 5, 6).unwrap().unwrap();
        let (_, ch2) = Workspace::remove_field(&tn, &fn_, af.len(), &us).unwrap();
        let after2 = apply_edits(main_shadow, ch2.get(&main2).unwrap());
        assert!(
            after2.contains("make (\\title2 _ -> Account title2)"),
            "{after2}"
        );
    }

    #[test]
    fn removing_field_after_unrelated_parse_error_preserves_other_declarations() {
        // Removing `count` when an unrelated earlier declaration has a tree-sitter
        // parse error must edit `two` and `three` cleanly without corrupting `one`.
        let types = "module Types exposing (Model)\n\ntype alias Model = { count : Int, other : Int }\n";
        let page = "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    x\n        |> (\\p ->\n            case p of\n                _ -> p)\n\ntwo : Model -> Int\ntwo { count } = count\n\nthree : Model -> Model\nthree m = { m | count = 1 }\n";
        let (dir, ws) = project(&[("Types.elm", types), ("Page.elm", page)]);
        let types_uri = uri_of(&dir, "Types.elm");
        let page_uri = uri_of(&dir, "Page.elm");

        let (tn, fn_, af, usages) = ws.prepare_remove_field(&types_uri, 2, 21).unwrap().unwrap();
        let (_, changes) = Workspace::remove_field(&tn, &fn_, af.len(), &usages).unwrap();
        let page_after = apply_edits(page, changes.get(&page_uri).unwrap());
        assert!(
            page_after.contains("one x =\n    x\n        |> (\\p ->\n            case p of\n                _ -> p)"),
            "unrelated declaration `one` must stay intact:\n{page_after}"
        );
        assert!(
            page_after.contains("two _ = (Debug.todo \"FIXME: Field Removal: count\")"),
            "record pattern and bound var in `two` must both update:\n{page_after}"
        );
        assert!(
            page_after.contains("three m = m"),
            "record update in `three` must simplify to `m`:\n{page_after}"
        );

        // Two-declaration variant (`one` and `two` only): must still update `{ count }` to `_`
        let page_two = "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    x\n        |> (\\p ->\n            case p of\n                _ -> p)\n\ntwo : Model -> Int\ntwo { count } = count\n";
        let (dir2, ws2) = project(&[("Types.elm", types), ("Page.elm", page_two)]);
        let types_uri2 = uri_of(&dir2, "Types.elm");
        let page_uri2 = uri_of(&dir2, "Page.elm");
        let (tn2, fn2, af2, usages2) = ws2
            .prepare_remove_field(&types_uri2, 2, 21)
            .unwrap()
            .unwrap();
        let (_, changes2) = Workspace::remove_field(&tn2, &fn2, af2.len(), &usages2).unwrap();
        let page_after2 = apply_edits(page_two, changes2.get(&page_uri2).unwrap());
        assert!(
            page_after2.contains("two _ = (Debug.todo \"FIXME: Field Removal: count\")"),
            "{page_after2}"
        );

        // Parse error inside a declaration spelling `count` must refuse
        let page_err = "module Page exposing (..)\n\nimport Types exposing (Model)\n\none : Model -> { a : Model -> Model, b : Int }\none x =\n    { a = (\\p ->\n            case p of\n                _ -> p)\n    , b = x.count\n    }\n\ntwo : Model -> Int\ntwo model =\n    model.count\n";
        let (dir3, ws3) = project(&[("Types.elm", types), ("Page.elm", page_err)]);
        let types_uri3 = uri_of(&dir3, "Types.elm");
        assert!(
            ws3.prepare_remove_field(&types_uri3, 2, 21)
                .unwrap()
                .is_err(),
            "removal must refuse when a declaration mentioning the field has a parse error"
        );

        // Broken declaration calling `Model` without spelling `count` must refuse
        let page_ctor = "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    (case x of\n        _ -> identity)\n        (Model 1 x)\n\ntwo : Model -> Int\ntwo model = model.count\n";
        let (dir4, ws4) = project(&[("Types.elm", types), ("Page.elm", page_ctor)]);
        let types_uri4 = uri_of(&dir4, "Types.elm");
        assert!(
            ws4.prepare_remove_field(&types_uri4, 2, 21)
                .unwrap()
                .is_err(),
            "removal must refuse when a broken declaration may call the record constructor"
        );

        // Many occurrences inside one declaration in fallback mode parse the slice once
        let accesses = (0..400).map(|_| "m.count").collect::<Vec<_>>().join(" + ");
        let page_many = format!(
            "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    x\n        |> (\\p ->\n            case p of\n                _ -> p)\n\nmany : Model -> Int\nmany m =\n    {accesses}\n"
        );
        let (dir5, ws5) = project(&[("Types.elm", types), ("Page.elm", &page_many)]);
        let types_uri5 = uri_of(&dir5, "Types.elm");
        let page_uri5 = uri_of(&dir5, "Page.elm");
        let (tn5, fn5, af5, usages5) = ws5
            .prepare_remove_field(&types_uri5, 2, 21)
            .unwrap()
            .unwrap();
        let (_, changes5) = Workspace::remove_field(&tn5, &fn5, af5.len(), &usages5).unwrap();
        assert_eq!(changes5.get(&page_uri5).map(Vec::len), Some(400));

        // File combining an unrelated parse error with syntax declined by `scan_elm_decls`
        // (such as a parenthesized record alias) still edits clean declarations via root fallback.
        let page_declined = "module Page exposing (..)\n\nimport Types exposing (Model)\n\ntype alias Other = ({ a : Int })\n\ntwo : Model -> Int\ntwo model =\n    model.count\n\none x =\n    x\n        |> (\\p ->\n            case p of\n                _ -> p)\n";
        let (dir6, ws6) = project(&[("Types.elm", types), ("Page.elm", page_declined)]);
        let types_uri6 = uri_of(&dir6, "Types.elm");
        let page_uri6 = uri_of(&dir6, "Page.elm");
        let (tn6, fn6, af6, usages6) = ws6
            .prepare_remove_field(&types_uri6, 2, 21)
            .unwrap()
            .unwrap();
        let (_, changes6) = Workspace::remove_field(&tn6, &fn6, af6.len(), &usages6).unwrap();
        let page_after6 = apply_edits(page_declined, changes6.get(&page_uri6).unwrap());
        assert!(
            page_after6.contains("two model =\n    (Debug.todo \"FIXME: Field Removal: count\")"),
            "{page_after6}"
        );
    }
}
