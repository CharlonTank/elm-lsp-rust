//! Field operations for the Elm workspace.
//!
//! Contains functions for renaming and removing fields and finding their
//! uses across the workspace. Which record a use belongs to comes from the
//! type inference of `field_inference`.

use std::collections::HashMap;
use std::path::PathBuf;
use lsp_types::*;

use crate::elm_scan::{scan_elm_decls, DeclEntry, DeclSpan};
use crate::field_inference::{
    expected_kinds_for, field_definition, field_name_at, field_references, parse_decl_span,
    remove_field, rename_field, DeclCtx, DeclTree, FieldEdit, FieldRemoval, Found, SourceModule,
};
use crate::parser::{range_of, to_point, LONG_SOURCE};
use crate::wording::{listed, NAMES};

use super::listed_items::removal_from_others;
use super::{FieldUsage, FieldUsageType, Workspace};

/// The type, the field, all the fields of its record and the uses that the
/// removal of the field changes
type PreparedRemoval = (String, String, Vec<String>, Vec<FieldUsage>);

impl Workspace {
    /// What removing a field changes, as far as the server can tell. `None`
    /// where no field of a type stands at the position, and an error that
    /// says why where the removal is not possible.
    pub fn field_removal_at(
        &self,
        uri: &Url,
        line: u32,
        character: u32,
    ) -> Option<Result<Found<PreparedRemoval>, String>> {
        let position = Position::new(line, character);
        let (tree, content) = self.parse_at(uri.as_str(), position)?;
        let point = to_point(position);
        let node = tree.root_node().descendant_for_point_range(point, point)?;
        let field_name = field_name_at(node, &content)?.to_string();
        // The record is that of a type alias, or of one variant of a custom type
        let mut holder = node;
        while !matches!(holder.kind(), "type_alias_declaration" | "union_variant") {
            holder = holder.parent()?;
        }
        let mut declaration = holder;
        while !matches!(declaration.kind(), "type_alias_declaration" | "type_declaration") {
            declaration = declaration.parent()?;
        }
        let type_name = content[declaration.child_by_field_name("name")?.byte_range()].to_string();
        let mut all_fields = Vec::new();
        collect_fields(holder, &content, &mut all_fields);
        if let Some(variable) = type_variable_left_unused(node, &content) {
            return Some(Err(format!(
                "Removing the field `{}` is not possible: it is the only field of {} at {}:{}:{} that uses the type variable `{}`, and the compiler does not let an alias keep a type variable that it does not use. Nothing was changed.",
                field_name,
                type_name,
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
            let usages = self.removal_usages(&type_name, &field_name, &removal.uses)?;
            Ok(removal.map(|_| (type_name, field_name, all_fields, usages)))
        }))
    }

    /// What removing the field does at each of its uses. Refuses if any
    /// inferred occurrence cannot be mapped cleanly to a valid removal edit.
    fn removal_usages(
        &self,
        type_name: &str,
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

        // `free` keeps, for the file of the use, the names that `free_names` gives
        // its text, as every constructor use of the file needs the same ones
        let build_usage = |root: tree_sitter::Node<'_>,
                           slice_source: &str,
                           full_source: &str,
                           free: &mut Option<String>,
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
                    let (constructor, above) = constructor_of(root, node)?;
                    if constructor.has_error() {
                        return None;
                    }
                    let call = above.filter(|call| {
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
                                free.get_or_insert_with(|| {
                                    free_names(&removal.constructor_fields[..at], full_source)
                                        .join(" ")
                                }),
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
                    None if source.len() > LONG_SOURCE => self.parse_parts(source, |code| {
                        code.contains(field_name) || code.contains(type_name)
                    }),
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
                    scan_elm_decls(source).map(|scanned| scanned.entries)
                } else {
                    None
                };
                let mut lines = LineCursor {
                    source,
                    line: 0,
                    start: 0,
                };
                let mut free: Option<String> = None;
                // Parse each affected declaration slice at most once per file so
                // many occurrences in one declaration stay O(N) instead of O(N^2).
                let mut slice_cache: HashMap<usize, Option<(DeclTree, DeclSpan)>> = HashMap::new();
                let mut out = Vec::with_capacity(items.len());
                for (idx, kind, edit) in items {
                    let usage = if !whole_file_has_error {
                        build_usage(root, source, source, &mut free, None, *kind, edit)
                    } else {
                        let entry = scanned.as_deref().and_then(|entries| {
                            declaration_holding(entries, lines.byte_of(edit.range.start)?)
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
                                        &mut free,
                                        Some(ctx),
                                        *kind,
                                        edit,
                                    )
                                })
                            }
                            None => build_usage(root, source, source, &mut free, None, *kind, edit),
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

    /// The edits that remove a field from a record type, from the uses that
    /// `field_removal_at` found, and what they do in words
    pub fn remove_field(
        type_name: &str,
        field_name: &str,
        total_fields: usize,
        usages: &[FieldUsage],
    ) -> Result<(String, HashMap<Url, Vec<TextEdit>>), String> {
        if total_fields <= 1 {
            return Err("Cannot remove the only field of a record type".to_string());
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
        let (tree, source) = self.parse_at(uri.as_str(), position)?;
        let point = to_point(position);
        let node = tree.root_node().descendant_for_point_range(point, point)?;
        let name = field_name_at(node, &source)?;
        Some((name.to_string(), range_of(node)))
    }

    /// The directories of the packages that elm.json names, in a fixed order
    fn package_dirs(&self) -> Vec<PathBuf> {
        let packages = self.listed_packages().into_iter();
        let mut dirs: Vec<PathBuf> = packages.map(|package| package.directory).collect();
        dirs.sort();
        dirs
    }

    /// What the field inference finds, which reads the project's modules as the index
    /// holds them and the directories of its packages. A refusal for a doubt names the
    /// packages that it had to do without.
    fn with_project_modules<T>(
        &self,
        run: impl FnOnce(&[SourceModule], &[PathBuf]) -> Option<Result<Found<T>, String>>,
    ) -> Option<Result<Found<T>, String>> {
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
        let mut found = run(&modules, &self.package_dirs())?;
        if let Ok(Found {
            doubt: Some(doubt), ..
        }) = &mut found
        {
            let missing = self.missing_packages();
            if !missing.is_empty() {
                let missing = listed(&missing, NAMES, "more");
                let refusal = doubt.refusal.trim_end_matches('.');
                doubt.refusal = format!("{refusal}. The compiler has not fetched these packages of elm.json yet, so nothing is known of their types: {missing}. Build the project once, and call again.");
            }
        }
        Some(found)
    }

    /// The edits that rename the field at `position` to `new_name`, found by
    /// type inference over the project. `None` where no field stands there,
    /// and an error that says why where the rename is not possible.
    pub fn rename_field_at(
        &self,
        uri: &Url,
        position: Position,
        new_name: &str,
    ) -> Option<Result<Found<Vec<Location>>, String>> {
        let point = to_point(position);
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
        Some(plan.map(|plan| plan.map(locations)))
    }

    /// The places that name the field at `position` for the same record, as
    /// a rename of it changes them, found by type inference over the project.
    /// `None` where no field stands there, and an error that says why where
    /// the server cannot tell the record.
    pub fn field_references_at(
        &self,
        uri: &Url,
        position: Position,
    ) -> Option<Result<Found<Vec<Location>>, String>> {
        let point = to_point(position);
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
        Some(found.map(|found| found.map(locations)))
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
        let point = to_point(position);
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
/// up to the removed field's, which `names` names, then that one, which it
/// discards: `(\_ -> Sketch)` or `(\document _ -> Sketch document)`.
fn leaving_argument(constructor: &str, names: &str) -> String {
    if names.is_empty() {
        return format!("(\\_ -> {constructor})");
    }
    format!("(\\{names} _ -> {constructor} {names})")
}

/// A name for each of the fields `before`, which the text of the module does
/// not hold: the field's own name, or that name numbered
pub(super) fn free_names(before: &[String], content: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for field in before {
        let name = std::iter::once(field.clone())
            .chain((2..).map(|number| format!("{field}{number}")))
            .find(|name| !holds_name(content, name) && !names.contains(name))
            .unwrap_or_default();
        names.push(name);
    }
    names
}

/// Whether `content` holds `name` other than as part of a longer identifier or
/// behind a dot (`.name`, `record.name`, `Module.name`), which no lambda variable shadows.
pub(super) fn holds_name(content: &str, name: &str) -> bool {
    let in_name = |c: char| c.is_alphanumeric() || c == '_';
    content.match_indices(name).any(|(at, _)| {
        let before = content[..at].chars().next_back();
        let after = content[at + name.len()..].chars().next();
        !before.is_some_and(|c| in_name(c) || c == '.') && !after.is_some_and(in_name)
    })
}

/// The line last asked for in a text and the byte where it starts, so that
/// positions asked in order scan the text once, and none scans more of it
/// than a scan from its start would
struct LineCursor<'a> {
    source: &'a str,
    line: u32,
    start: usize,
}

impl LineCursor<'_> {
    /// Byte offset of a `(line, column)` position (tree-sitter byte-column
    /// units), `None` past the text
    fn byte_of(&mut self, pos: Position) -> Option<usize> {
        if pos.line < self.line {
            (self.line, self.start) = (0, 0);
        }
        // A position past the lines of the text leaves the cursor where it was
        let start = line_start(self.source.as_bytes(), self.line, self.start, pos.line)?;
        (self.line, self.start) = (pos.line, start);
        let byte = start + pos.character as usize;
        (byte <= self.source.len()).then_some(byte)
    }
}

/// The byte where the line `target` starts,
/// found by scanning `bytes` from byte `offset`,
/// where the line `line` starts
fn line_start(bytes: &[u8], mut line: u32, mut offset: usize, target: u32) -> Option<usize> {
    while line < target {
        let next = bytes[offset..].iter().position(|&b| b == b'\n')?;
        offset += next + 1;
        line += 1;
    }
    Some(offset)
}

/// The declaration among `entries` whose span holds `byte`, its end included.
/// `scan_elm_decls` gives each declaration from a token at column 0 to its
/// last token, in the order of the text, and the next one starts at column 0
/// after a newline, so each span starts before it ends and after the end of
/// the one before, and a binary search finds the one holding a byte.
fn declaration_holding(entries: &[DeclEntry], byte: usize) -> Option<&DeclEntry> {
    let after = entries.partition_point(|e| e.span.start_byte <= byte);
    let entry = &entries[after.checked_sub(1)?];
    (byte <= entry.span.end_byte).then_some(entry)
}

/// The `value_expr` that is `node` or holds it, and its parent, found in one
/// walk from `root`, the root of the tree, down along the children that hold
/// `node`: the walk that `Node::parent` makes for each parent
fn constructor_of<'t>(
    root: tree_sitter::Node<'t>,
    node: tree_sitter::Node<'t>,
) -> Option<(tree_sitter::Node<'t>, Option<tree_sitter::Node<'t>>)> {
    let mut found = None;
    let (mut at, mut above) = (root, None);
    loop {
        if at.kind() == "value_expr" {
            found = Some((at, above));
        }
        if at.id() == node.id() {
            return found;
        }
        above = Some(at);
        at = at.child_with_descendant(node)?;
    }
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
            parent.parent()?,
            "record_type",
            FieldUsageType::Definition,
            source,
            to_range,
        ),
        "field" => {
            // `removal_from_list` turns down a container that is not a clean record expression
            let container = parent.parent()?;
            let is_update = container.child_by_field_name("baseRecord").is_some();
            let usage_type = if is_update {
                FieldUsageType::RecordUpdate
            } else {
                FieldUsageType::RecordLiteral
            };
            removal_from_list(
                parent,
                container,
                "record_expr",
                usage_type,
                source,
                to_range,
            )
        }
        "lower_pattern" => removal_from_list(
            parent,
            parent.parent()?,
            "record_pattern",
            FieldUsageType::RecordPattern,
            source,
            to_range,
        ),
        _ => None,
    }
}

/// The removal of `item` from `container`, the record type, expression or
/// pattern that lists it, with one of the separators beside it and the
/// comments about it. The only item takes the record with it: an extensible
/// record type and a record update leave their base, a pattern leaves `_`, and
/// a record type or expression leaves `{}`.
fn removal_from_list(
    item: tree_sitter::Node,
    container: tree_sitter::Node,
    expected_container: &str,
    usage_type: FieldUsageType,
    source: &str,
    to_range: &dyn Fn(tree_sitter::Point, tree_sitter::Point) -> Range,
) -> Option<(FieldUsageType, Range, String)> {
    if container.kind() != expected_container || container.has_error() {
        return None;
    }
    let (from, to, left) = removal_from_others(item, ",", source).unwrap_or_else(|| {
        let left = match container.child_by_field_name("baseRecord") {
            Some(base) => source[base.byte_range()].to_string(),
            None if usage_type == FieldUsageType::RecordPattern => "_".to_string(),
            None => "{}".to_string(),
        };
        (container.start_position(), container.end_position(), left)
    });
    Some((usage_type, to_range(from, to), left))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_use_is_inside_another_where_another_range_of_its_file_holds_it() {
        use super::{inside_another, FieldUsage, FieldUsageType};
        use lsp_types::{Position, Range};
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

    use super::super::test_support::{edited, long_module, project, thousands_of_fields, uri_of};
    use super::*;

    impl Workspace {
        /// What removing a field changes, where the server can tell every use of it
        fn prepare_remove_field(
            &self,
            uri: &Url,
            line: u32,
            character: u32,
        ) -> Option<Result<PreparedRemoval, String>> {
            let found = self.field_removal_at(uri, line, character)?;
            Some(found.and_then(Found::all))
        }
    }

    #[test]
    fn a_removal_turns_down_a_list_that_is_not_a_clean_record_of_its_kind() {
        // Field inference refuses a use in a declaration that does not parse before
        // a removal is built, so this asks `removal_at` of the trees directly
        let parser = crate::parser::ElmParser::new();
        let to_range = |from: tree_sitter::Point, to: tree_sitter::Point| Range {
            start: Position::new(from.row as u32, from.column as u32),
            end: Position::new(to.row as u32, to.column as u32),
        };
        let removal = |source: &str, at: &str| {
            let tree = parser.parse(source).unwrap();
            let byte = source.find(at).unwrap();
            let node = tree
                .root_node()
                .descendant_for_byte_range(byte, byte)
                .unwrap();
            removal_at(node, source, "count", &to_range).map(|(usage_type, _, _)| usage_type)
        };
        // A record expression that holds an error, and the same one without it
        assert_eq!(
            removal("x =\n    { count = 1, other = (2 }\n", "count"),
            None
        );
        assert_eq!(
            removal("x =\n    { count = 1, other = 2 }\n", "count"),
            Some(FieldUsageType::RecordLiteral)
        );
        // A lambda's argument is a lower pattern that no record pattern lists
        assert_eq!(removal("f =\n    \\count -> count\n", "count"), None);
        assert_eq!(
            removal("f { count } =\n    count\n", "count"),
            Some(FieldUsageType::RecordPattern)
        );
    }

    #[test]
    fn the_line_cursor_gives_the_byte_of_a_position_as_a_scan_from_the_start_does() {
        // The scan from the start of the text for each position
        fn scanned(source: &str, pos: Position) -> Option<usize> {
            let mut offset = 0usize;
            for _ in 0..pos.line {
                offset += source.as_bytes()[offset..]
                    .iter()
                    .position(|&b| b == b'\n')?
                    + 1;
            }
            let byte = offset + pos.character as usize;
            (byte <= source.len()).then_some(byte)
        }
        for source in ["", "\n", "a", "ab\ncd\n", "ab\n\ncd", "é\nxyz\n\n"] {
            let mut lines = LineCursor {
                source,
                line: 0,
                start: 0,
            };
            // Asked out of order, past the end of lines and past the text
            for line in [3u32, 0, 1, 5, 2, 0, 4] {
                for character in [0u32, 1, 2, 3, 9] {
                    let pos = Position::new(line, character);
                    assert_eq!(
                        lines.byte_of(pos),
                        scanned(source, pos),
                        "{source:?} {pos:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_line_cursor_keeps_the_last_line_asked_and_where_it_starts() {
        // Lines start at bytes 0, 3, 6 and 7
        let mut lines = LineCursor {
            source: "ab\ncd\n\nef",
            line: 0,
            start: 0,
        };
        let mut ask = |line: u32| {
            lines.byte_of(Position::new(line, 0));
            (lines.line, lines.start)
        };
        assert_eq!(ask(1), (1, 3), "forward");
        assert_eq!(ask(3), (3, 7), "forward again");
        assert_eq!(ask(3), (3, 7), "the same line");
        assert_eq!(ask(1), (1, 3), "back");
        assert_eq!(ask(9), (1, 3), "past the lines of the text");
    }

    #[test]
    fn the_declaration_holding_a_byte_is_the_first_whose_span_holds_it() {
        let entry = |start_byte: usize, end_byte: usize| DeclEntry {
            kind: crate::elm_scan::DeclKind::Value,
            name: String::new(),
            span: DeclSpan {
                start_byte,
                end_byte,
                start_line: 0,
                start_col: 0,
            },
        };
        for spans in [vec![(0, 4), (6, 9), (12, 20)], vec![(3, 3), (5, 7)], vec![]] {
            let entries: Vec<DeclEntry> = spans.iter().map(|&(s, e)| entry(s, e)).collect();
            for byte in 0..24 {
                let linear = spans.iter().position(|&(s, e)| s <= byte && byte <= e);
                let found = declaration_holding(&entries, byte).map(|d| {
                    spans
                        .iter()
                        .position(|&(s, e)| (s, e) == (d.span.start_byte, d.span.end_byte))
                        .unwrap()
                });
                assert_eq!(found, linear, "{spans:?} {byte}");
            }
        }
    }

    #[test]
    fn the_constructor_at_an_identifier_is_the_value_expression_that_node_parent_finds() {
        let (mut checked, mut without, mut with_errors) = (0, 0, 0);
        let parser = crate::parser::ElmParser::new();
        for (place, source) in super::super::test_support::fixture_sources() {
            let tree = parser.parse(&source).unwrap();
            let root = tree.root_node();
            with_errors += usize::from(root.has_error());
            // Each node with whether a node that can hold a constructor use holds it
            let mut stack = vec![(root, false)];
            while let Some((node, held)) = stack.pop() {
                let held = held
                    || matches!(
                        node.kind(),
                        "value_expr"
                            | "union_pattern"
                            | "nullary_constructor_argument_pattern"
                            | "ERROR"
                    );
                let mut cursor = node.walk();
                stack.extend(node.children(&mut cursor).map(|child| (child, held)));
                // A removal asks it of the identifier where a constructor use
                // starts: a value, a pattern, which it turns down, or in a tree
                // with errors either of them
                if !held || node.kind() != "upper_case_identifier" {
                    continue;
                }
                let expected = std::iter::successors(Some(node), |n| n.parent())
                    .find(|n| n.kind() == "value_expr")
                    .map(|found| (found, found.parent()));
                assert_eq!(constructor_of(root, node), expected, "{place}");
                checked += 1;
                without += usize::from(expected.is_none());
            }
        }
        assert!(
            checked > without && without > 0 && with_errors > 0,
            "{checked} {without} {with_errors}"
        );
    }

    #[test]
    fn a_constructor_use_left_a_function_takes_names_that_its_own_file_leaves_free() {
        let account = "module Account exposing (Account)\n\n\ntype alias Account =\n    { title : String\n    , owner : String\n    }\n";
        let uses: String = (0..3)
            .map(|k| format!("use{k} : Account\nuse{k} =\n    make Account\n\n\n"))
            .collect();
        let make =
            "make : (String -> String -> Account) -> Account\nmake f =\n    f \"a\" \"b\"\n\n\n";
        let taken = format!("module Taken exposing (..)\n\nimport Account exposing (Account)\n\n\ntitle : String\ntitle =\n    \"taken\"\n\n\n{make}{uses}");
        let free = format!(
            "module Free exposing (..)\n\nimport Account exposing (Account)\n\n\n{make}{uses}"
        );
        let (dir, workspace) = project(&[
            ("Account.elm", account),
            ("Taken.elm", &taken),
            ("Free.elm", &free),
        ]);
        let (type_name, field, fields, usages) = workspace
            .prepare_remove_field(&uri_of(&dir, "Account.elm"), 5, 6)
            .unwrap()
            .unwrap();
        let (_, changes) =
            Workspace::remove_field(&type_name, &field, fields.len(), &usages).unwrap();
        let taken_after = edited(&dir, &changes, "Taken.elm");
        let free_after = edited(&dir, &changes, "Free.elm");
        assert_eq!(
            taken_after
                .matches("make (\\title2 _ -> Account title2)")
                .count(),
            3,
            "{taken_after}"
        );
        assert_eq!(
            free_after
                .matches("make (\\title _ -> Account title)")
                .count(),
            3,
            "{free_after}"
        );
    }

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
    fn a_field_goes_from_the_record_that_a_variant_holds() {
        let page = "module Page exposing (..)\n\n\ntype Page a\n    = Home\n    | Loaded { title : String, shown : a, count : Int }\n    | Failed { title : String }\n\n\nload : String -> Page Bool\nload title =\n    if title == \"\" then\n        Failed { title = \"No title\" }\n\n    else\n        Loaded { title = title, shown = True, count = 1 }\n\n\ntitleOf : Page a -> String\ntitleOf page =\n    case page of\n        Home ->\n            \"Home\"\n\n        Loaded loaded ->\n            loaded.title\n\n        Failed { title } ->\n            title\n";
        let removed = |line: u32, character: u32| {
            let (dir, workspace) = project(&[("Page.elm", page)]);
            let uri = uri_of(&dir, "Page.elm");
            let removal = workspace.prepare_remove_field(&uri, line, character);
            let (holder, field, fields, usages) = removal.unwrap()?;
            let removed = Workspace::remove_field(&holder, &field, fields.len(), &usages);
            let (said, changes) = removed?;
            Ok::<_, String>((said, apply_edits(page, &changes[&uri])))
        };

        // A custom type can have a type variable that it does not use
        let (said, after) = removed(5, 31).unwrap();
        assert_eq!(said, "Removed field 'shown' from 'Page', removed from 1 record literal(s)");
        let without = page.replace(", shown : a", "").replace(", shown = True", "");
        assert_eq!(after, without);

        // The other variant has a field of that name too
        let (said, after) = removed(5, 15).unwrap();
        assert_eq!(
            said,
            "Removed field 'title' from 'Page', replaced 1 field access(es) with Debug.todo, removed from 1 record literal(s)"
        );
        let without = page
            .replace("Loaded { title : String, ", "Loaded { ")
            .replace("Loaded { title = title, ", "Loaded { ")
            .replace("loaded.title", "(Debug.todo \"FIXME: Field Removal: title\")");
        assert_eq!(after, without);

        let refused = removed(6, 15).unwrap_err();
        assert_eq!(refused, "Cannot remove the only field of a record type");
    }

    #[test]
    fn constructor_uses_in_a_file_with_a_parse_error_change_as_in_the_same_file_without_it() {
        // The same declarations, built from the slices of a file with an unrelated
        // parse error and from the tree of the whole file without it
        let types =
            "module Types exposing (Model)\n\ntype alias Model = { count : Int, other : Int }\n";
        let declarations = "count : Int\ncount =\n    3\n\n\nmake : (Int -> Int -> Model) -> Model\nmake f =\n    f 1 2\n\n\nfull : Model\nfull =\n    Model 1 2\n\n\nbare : Model\nbare =\n    make Model\n\n\npartial : Int -> Model\npartial =\n    Model count\n\n\nnested : List Model\nnested =\n    [ make (\\a b -> Model a b), (Model 4) 5 ]\n";
        let header = "module Page exposing (..)\n\nimport Types exposing (Model)\n\n\n";
        let broken = "one x =\n    (case x of\n        _ -> x\n\n\n";
        let removed = |page: &str| {
            let (dir, ws) = project(&[("Types.elm", types), ("Page.elm", page)]);
            let (tn, fn_, af, usages) = ws
                .prepare_remove_field(&uri_of(&dir, "Types.elm"), 2, 34)
                .unwrap()
                .unwrap();
            assert_eq!(fn_, "other");
            let (_, changes) = Workspace::remove_field(&tn, &fn_, af.len(), &usages).unwrap();
            apply_edits(page, changes.get(&uri_of(&dir, "Page.elm")).unwrap())
        };
        // `bare` comes first, and its own slice does not hold `count`, so names taken
        // from a slice instead of the whole file would leave it `count`
        let with_error = removed(&format!("{header}{broken}{declarations}"));
        let without = removed(&format!("{header}{declarations}"));
        assert_eq!(with_error.replacen(broken, "", 1), without);
        // `count` is a name of the file, so the function left in its place takes `count2`
        assert!(
            without.contains("make (\\count2 _ -> Model count2)"),
            "{without}"
        );
    }

    #[test]
    fn uses_that_cannot_be_told_are_a_doubt_and_leave_the_others_to_be_changed() {
        let types =
            "module Types exposing (Model)\n\ntype alias Model = { count : Int, label : String }\n";
        let page = "module Page exposing (..)\n\nimport Types exposing (Model)\n\ntold : Model -> Int\ntold model =\n    model.count\n\nuntold =\n    (missing 1).count\n";
        let (dir, workspace) = project(&[("Types.elm", types), ("Page.elm", page)]);
        let types_uri = uri_of(&dir, "Types.elm");
        let page_uri = uri_of(&dir, "Page.elm");

        let refused = workspace.prepare_remove_field(&types_uri, 2, 21).unwrap();
        let refusal = refused.unwrap_err();
        assert!(refusal.ends_with("Nothing was changed."), "{refusal}");
        let found = workspace.field_removal_at(&types_uri, 2, 21).unwrap();
        let found = found.unwrap();
        let reason = found.doubt.unwrap().reason;
        assert!(refusal.contains(&reason), "{reason}");
        assert!(reason.contains("Page.elm:10:17"), "{reason}");
        let (type_name, field, all_fields, usages) = found.uses;
        let (_, changes) =
            Workspace::remove_field(&type_name, &field, all_fields.len(), &usages).unwrap();
        assert_eq!(
            apply_edits(types, &changes[&types_uri]),
            "module Types exposing (Model)\n\ntype alias Model = { label : String }\n"
        );
        assert_eq!(
            apply_edits(page, &changes[&page_uri]),
            page.replace(
                "model.count",
                "(Debug.todo \"FIXME: Field Removal: count\")"
            )
        );

        let renamed = workspace.rename_field_at(&types_uri, Position::new(2, 21), "total");
        let renamed = renamed.unwrap().unwrap();
        assert_eq!(renamed.uses.len(), 2);
        assert_eq!(renamed.doubt.map(|doubt| doubt.reason), Some(reason));
    }

    #[test]
    fn a_field_goes_and_changes_its_name_in_a_module_too_long_to_be_parsed_whole() {
        let fields = thousands_of_fields();
        let reader = "module Reader exposing (..)\n\nimport Words exposing (Words)\n\n\nx : Words -> String\nx words =\n    words.word5\n";
        let files = [
            ("Words.elm", &*long_module(&fields)),
            ("Reader.elm", reader),
        ];
        let (dir, workspace) = project(&files);
        let uri = uri_of(&dir, "Words.elm");
        // The first field gives its brace to the next, and the others go with the comma before them
        for at in [0, 5, 8_999] {
            let mut left = fields.clone();
            left.remove(at);
            let (name, removed, all, usages) = workspace
                .prepare_remove_field(&uri, 4 + at as u32, 6)
                .unwrap()
                .unwrap();
            let (_, changes) =
                Workspace::remove_field(&name, &removed, all.len(), &usages).unwrap();
            let after = edited(&dir, &changes, "Words.elm");
            assert!(after == long_module(&left), "{removed}: {changes:?}");
        }

        let mut renamed = fields.clone();
        renamed[5].0 = "label".to_string();
        let found = workspace.rename_field_at(&uri, Position::new(9, 6), "label");
        let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
        for place in found.unwrap().unwrap().uses {
            let edit = TextEdit::new(place.range, "label".to_string());
            changes.entry(place.uri).or_default().push(edit);
        }
        assert!(edited(&dir, &changes, "Words.elm") == long_module(&renamed));
        let expected = reader.replace("word5", "label");
        assert_eq!(edited(&dir, &changes, "Reader.elm"), expected);
    }

    #[test]
    fn the_comments_of_a_record_stay_with_the_fields_that_they_are_about() {
        // Each field on lines of its own, as elm-format lays them out
        let commented = [
            ("a", "a : Int -- of a"),
            ("b", "b : { x : Int } -- of b"),
            ("c", "c : Int -- of c"),
        ];
        let above =
            "\n\n    -- above b\n    {- and b -}\n    , b : Int\n\n    -- above c\n    , c : Int";
        let with = |fields: &[&str]| format!("    {{ {}\n    }}", fields.join("\n    , "));
        let without = |left_out: &str| {
            let left = commented.iter().filter(|(name, _)| *name != left_out);
            with(&left.map(|(_, field)| *field).collect::<Vec<_>>())
        };
        let all = with(&commented.map(|(_, field)| field));
        let cases = [
            ("a", all.clone(), without("a")),
            ("b", all.clone(), without("b")),
            ("c", all, without("c")),
            // A comment above a field goes with it, and becomes the first line of a new first one
            (
                "a",
                format!("    {{ a : Int{above}\n    }}"),
                "    { -- above b\n      {- and b -}\n      b : Int\n\n    -- above c\n    , c : Int\n    }".to_string(),
            ),
            (
                "b",
                format!("    {{ a : Int{above}\n    }}"),
                "    { a : Int\n\n    -- above c\n    , c : Int\n    }".to_string(),
            ),
            (
                "c",
                format!("    {{ a : Int{above}\n    }}"),
                "    { a : Int\n\n    -- above b\n    {- and b -}\n    , b : Int\n    }".to_string(),
            ),
            (
                "a",
                "    { -- of a\n      a : Int\n\n    -- of b\n    , b : Int\n    }".to_string(),
                "    { -- of b\n      b : Int\n    }".to_string(),
            ),
            // The title of several fields stays with the others
            (
                "a",
                "    { -- Dates\n      a : Int\n    , b : Int\n    }".to_string(),
                "    { -- Dates\n      b : Int\n    }".to_string(),
            ),
            (
                "b",
                "    { a : Int\n\n    -- Dates\n    , b : Int\n    , c : Int\n    }".to_string(),
                "    { a : Int\n\n    -- Dates\n    , c : Int\n    }".to_string(),
            ),
            // On one line, and with the commas at the ends of the lines
            (
                "b",
                "    { a : Int {- of a -}, b : Int, c : Int }".to_string(),
                "    { a : Int {- of a -}, c : Int }".to_string(),
            ),
            (
                "b",
                "    { a : Int, -- of a\n      b : Int, -- of b\n      c : Int -- of c\n    }".to_string(),
                "    { a : Int, -- of a\n      c : Int -- of c\n    }".to_string(),
            ),
            // A comment on a line of its own is about what comes below it
            (
                "a",
                "    { a : Int\n    , -- of b\n      b : Int\n    }".to_string(),
                "    { -- of b\n      b : Int\n    }".to_string(),
            ),
            (
                "a",
                "    { a : Int, -- of a\n      -- of b\n      b : Int\n    }".to_string(),
                "    { -- of b\n      b : Int\n    }".to_string(),
            ),
            (
                "b",
                "    { a : Int,\n      b : Int, -- of b\n      -- of c\n      c : Int\n    }".to_string(),
                "    { a : Int,\n      -- of c\n      c : Int\n    }".to_string(),
            ),
            (
                "c",
                "    { a : Int,\n      b : Int,\n      c : Int\n    }".to_string(),
                "    { a : Int,\n      b : Int\n    }".to_string(),
            ),
        ];
        for (field, before, after) in cases {
            // In the type, and in a value that is written the same way
            let module = |record: &str| {
                let value = record
                    .replace("{ x : Int }", "{ x = 1 }")
                    .replace(" : Int", " = 1")
                    .replace(" : ", " = ");
                format!("module Types exposing (..)\n\n\ntype alias T =\n{record}\n\n\nt : T\nt =\n{value}\n")
            };
            let source = module(&before);
            let (dir, workspace) = project(&[("Types.elm", &source)]);
            let uri = uri_of(&dir, "Types.elm");
            let named = format!("{field} : ");
            let at = |line: &str| line.find(&named).map(|column| column as u32);
            let mut lines = source.lines().enumerate();
            let (row, column) = lines
                .find_map(|(row, line)| Some((row, at(line)?)))
                .unwrap();
            let prepared = workspace.prepare_remove_field(&uri, row as u32, column);
            let (name, removed, fields, usages) = prepared.unwrap().unwrap();
            let (_, changes) =
                Workspace::remove_field(&name, &removed, fields.len(), &usages).unwrap();
            assert_eq!(
                edited(&dir, &changes, "Types.elm"),
                module(&after),
                "{before}"
            );
        }
    }

    #[test]
    fn removing_field_after_unrelated_parse_error_preserves_other_declarations() {
        // Removing `count` when an unrelated earlier declaration has a tree-sitter
        // parse error must edit `two` and `three` cleanly without corrupting `one`.
        let types = "module Types exposing (Model)\n\ntype alias Model = { count : Int, other : Int }\n";
        let page = "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    (case x of\n        _ -> x\n\ntwo : Model -> Int\ntwo { count } = count\n\nthree : Model -> Model\nthree m = { m | count = 1 }\n";
        let (dir, ws) = project(&[("Types.elm", types), ("Page.elm", page)]);
        let types_uri = uri_of(&dir, "Types.elm");
        let page_uri = uri_of(&dir, "Page.elm");

        let (tn, fn_, af, usages) = ws.prepare_remove_field(&types_uri, 2, 21).unwrap().unwrap();
        let (_, changes) = Workspace::remove_field(&tn, &fn_, af.len(), &usages).unwrap();
        let page_after = apply_edits(page, changes.get(&page_uri).unwrap());
        assert!(
            page_after.contains("one x =\n    (case x of\n        _ -> x"),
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
        let page_two = "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    (case x of\n        _ -> x\n\ntwo : Model -> Int\ntwo { count } = count\n";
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
        let page_err = "module Page exposing (..)\n\nimport Types exposing (Model)\n\none : Model -> { a : Model -> Model, b : Int }\none x =\n    { a = (\\p ->\n            case p of\n                _ -> p))\n    , b = x.count\n    }\n\ntwo : Model -> Int\ntwo model =\n    model.count\n";
        let (dir3, ws3) = project(&[("Types.elm", types), ("Page.elm", page_err)]);
        let types_uri3 = uri_of(&dir3, "Types.elm");
        assert!(
            ws3.prepare_remove_field(&types_uri3, 2, 21)
                .unwrap()
                .is_err(),
            "removal must refuse when a declaration mentioning the field has a parse error"
        );

        // Broken declaration calling `Model` without spelling `count` must refuse
        let page_ctor = "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    (case x of\n        _ -> identity))\n        (Model 1 x)\n\ntwo : Model -> Int\ntwo model = model.count\n";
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
            "module Page exposing (..)\n\nimport Types exposing (Model)\n\none x =\n    (case x of\n        _ -> x\n\nmany : Model -> Int\nmany m =\n    {accesses}\n"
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
        let page_declined = "module Page exposing (..)\n\nimport Types exposing (Model)\n\ntype alias Other = ({ a : Int })\n\ntwo : Model -> Int\ntwo model =\n    model.count\n\none x =\n    (case x of\n        _ -> x\n";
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
