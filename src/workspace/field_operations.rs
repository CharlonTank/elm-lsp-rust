//! Field operations for the Elm workspace.
//!
//! Contains functions for renaming and removing fields and finding their
//! uses across the workspace. Which record a use belongs to comes from the
//! type inference of `field_inference`.

use std::collections::HashMap;
use std::path::PathBuf;
use tower_lsp::lsp_types::*;

use crate::field_inference::{
    field_definition, field_name_at, field_references, remove_field, rename_field, FieldEdit,
    FieldRemoval, SourceModule,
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
        let (tree, content) = self.parsed.get(uri.as_str())?;
        let point = tree_sitter::Point::new(line as usize, character as usize);
        let node = tree.root_node().descendant_for_point_range(point, point)?;
        let field_name = field_name_at(node, content)?.to_string();
        let mut alias = node;
        while alias.kind() != "type_alias_declaration" {
            alias = alias.parent()?;
        }
        let type_alias_name = content[alias.child_by_field_name("name")?.byte_range()].to_string();
        let mut all_fields = Vec::new();
        collect_fields(alias, content, &mut all_fields);
        if let Some(variable) = type_variable_left_unused(node, content) {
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
            remove_field(modules, dirs, Some(&self.package_cache), uri.as_str(), point)
        })?;
        Some(removal.map(|removal| {
            let usages = self.removal_usages(&field_name, &removal);
            (type_alias_name, field_name, all_fields, usages)
        }))
    }

    /// What removing the field does at each of its uses
    fn removal_usages(&self, field_name: &str, removal: &FieldRemoval) -> Vec<FieldUsage> {
        let todo = format!("(Debug.todo \"FIXME: Field Removal: {}\")", field_name);
        let mut usages = Vec::new();
        let bound = removal.bound.iter().map(|edit| (edit, true));
        for (edit, is_bound) in removal.fields.iter().map(|edit| (edit, false)).chain(bound) {
            let Some((tree, source)) = self.parsed.get(&edit.uri) else {
                continue;
            };
            let start = tree_sitter::Point::new(
                edit.range.start.line as usize,
                edit.range.start.character as usize,
            );
            let Some(node) = tree.root_node().descendant_for_point_range(start, start) else {
                continue;
            };
            let removed = if is_bound {
                Some((FieldUsageType::PatternVariable, edit.range, todo.clone()))
            } else {
                removal_at(node, source, field_name)
            };
            if let Some((usage_type, range, replacement)) = removed {
                usages.push(FieldUsage {
                    uri: edit.uri.clone(),
                    usage_type,
                    range,
                    replacement,
                });
            }
        }
        if let Some(at) = removal
            .constructor_fields
            .iter()
            .position(|name| name == field_name)
        {
            for edit in &removal.constructor_calls {
                let Some((tree, source)) = self.parsed.get(&edit.uri) else {
                    continue;
                };
                let start = tree_sitter::Point::new(
                    edit.range.start.line as usize,
                    edit.range.start.character as usize,
                );
                let Some(constructor) = tree
                    .root_node()
                    .descendant_for_point_range(start, start)
                    .and_then(|node| {
                        std::iter::successors(Some(node), |n| n.parent())
                            .find(|n| n.kind() == "value_expr")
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
                    Some(argument) => {
                        let before = at.checked_sub(1).map_or(constructor, |idx| arguments[idx]);
                        (
                            Range {
                                start: range_of(before).end,
                                end: range_of(*argument).end,
                            },
                            String::new(),
                        )
                    }
                    None => (
                        range_of(constructor),
                        leaving_argument(
                            &source[constructor.byte_range()],
                            &removal.constructor_fields[..at],
                            source,
                        ),
                    ),
                };
                usages.push(FieldUsage {
                    uri: edit.uri.clone(),
                    usage_type: FieldUsageType::ConstructorUse,
                    range,
                    replacement,
                });
            }
        }
        usages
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
        for usage in usages {
            let Ok(url) = Url::parse(&usage.uri) else {
                continue;
            };
            // A use inside the stretch that another one removes goes with it,
            // as the access in `{ r | name = r.name ++ "!" }`
            let inside = usages.iter().any(|other| {
                other.uri == usage.uri
                    && other.range != usage.range
                    && contains(&other.range, &usage.range)
            });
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
        let (tree, source) = self.parsed.get(uri.as_str())?;
        let point = tree_sitter::Point::new(position.line as usize, position.character as usize);
        let node = tree.root_node().descendant_for_point_range(point, point)?;
        let name = field_name_at(node, source)?;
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
                let (tree, source) = self.parsed.get(uri)?;
                Some(SourceModule { uri, source, tree })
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
            field_references(modules, dirs, Some(&self.package_cache), uri.as_str(), point)
        })?;
        Some(found.map(locations))
    }

    /// The field of a record type that declares the field at `position`, found
    /// by type inference over every file of the index, an Evergreen snapshot
    /// that was opened among them. `None` where the server cannot tell it.
    pub fn field_definition_at(&self, uri: &Url, position: Position) -> Option<Location> {
        let modules: Vec<SourceModule> = self
            .parsed
            .iter()
            .map(|(uri, (tree, source))| SourceModule { uri, source, tree })
            .collect();
        let point = tree_sitter::Point::new(position.line as usize, position.character as usize);
        let found = field_definition(
            &modules,
            &self.package_dirs(),
            Some(&self.package_cache),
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

fn contains(outer: &Range, inner: &Range) -> bool {
    let key = |p: &Position| (p.line, p.character);
    key(&outer.start) <= key(&inner.start) && key(&inner.end) <= key(&outer.end)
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

/// What removing the field does at the identifier `node`: the kind of use,
/// the stretch to replace and the text that takes its place. An access and
/// an accessor give way to `Debug.todo`, and in a record type, expression or
/// pattern the field goes with the separator next to it.
fn removal_at(
    node: tree_sitter::Node,
    source: &str,
    field_name: &str,
) -> Option<(FieldUsageType, Range, String)> {
    let parent = node.parent()?;
    match parent.kind() {
        "field_access_expr" => Some((
            FieldUsageType::FieldAccess,
            range_of(parent),
            format!("(Debug.todo \"FIXME: Field Removal: {}\")", field_name),
        )),
        "field_accessor_function_expr" => Some((
            FieldUsageType::FieldAccessor,
            range_of(parent),
            format!(
                "(\\_ -> Debug.todo \"FIXME: Field Removal: {}\")",
                field_name
            ),
        )),
        "field_type" => removal_from_list(parent, FieldUsageType::Definition, source),
        "field" => {
            let is_update = parent
                .parent()
                .and_then(|record| record.child_by_field_name("baseRecord"))
                .is_some();
            let usage_type = if is_update {
                FieldUsageType::RecordUpdate
            } else {
                FieldUsageType::RecordLiteral
            };
            removal_from_list(parent, usage_type, source)
        }
        "lower_pattern" => removal_from_list(parent, FieldUsageType::RecordPattern, source),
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
    usage_type: FieldUsageType,
    source: &str,
) -> Option<(FieldUsageType, Range, String)> {
    let container = item.parent()?;
    let mut cursor = container.walk();
    let items: Vec<tree_sitter::Node> = container
        .named_children(&mut cursor)
        .filter(|child| child.kind() == item.kind())
        .collect();
    let index = items.iter().position(|other| other.id() == item.id())?;
    let span = |from: tree_sitter::Point, to: tree_sitter::Point| Range {
        start: Position::new(from.row as u32, from.column as u32),
        end: Position::new(to.row as u32, to.column as u32),
    };
    if let Some(next) = items.get(index + 1) {
        return Some((
            usage_type,
            span(item.start_position(), next.start_position()),
            String::new(),
        ));
    }
    if index > 0 {
        return Some((
            usage_type,
            span(items[index - 1].end_position(), item.end_position()),
            String::new(),
        ));
    }
    let replacement = match container.child_by_field_name("baseRecord") {
        Some(base) => source[base.byte_range()].to_string(),
        None if usage_type == FieldUsageType::RecordPattern => "_".to_string(),
        None => "{}".to_string(),
    };
    Some((usage_type, range_of(container), replacement))
}

#[cfg(test)]
mod tests {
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
}
