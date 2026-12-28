//! Adding a field to a record type and to the records that are built of it.

use lsp_types::{Location, Range, TextEdit, Url};
use serde::Deserialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use tree_sitter::{Node, Point};

use super::brackets::{as_argument, given_to};
use super::names::Names;
use super::replacements::{has_lines, with_margin};
use super::resolve::{ModuleView, Namespace, Reading, Target};
use super::variant_mentions::name_of_declaration;
use super::variant_operations::{behind_the_line_comment, code_end};
use super::{ElmModule, Workspace};
use crate::elm_scan::code_of;
use crate::field_inference::words;
use crate::parallel::in_parallel;
use crate::parser::{range_of, to_point, to_position, LONG_SOURCE};
use crate::wording::name_of;

/// From so many fields on a type is known by their names: no record has all of
/// those unless it is one of that type
const SEVERAL_FIELDS: usize = 8;
/// How many of those names are looked for at once
const NAMES_TRIED: usize = 8;
/// From so many fields on nobody calls the constructor of a type
const MANY_FIELDS: usize = 50;

/// A field that a record type gets
#[derive(Debug, Clone)]
pub struct NewField {
    pub name: String,
    /// Its type
    pub annotation: String,
    /// The code that the records have for it, `Debug.todo` where none is given
    pub value: Option<NewValue>,
}

/// The code that records get for a field
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum NewValue {
    /// The same in all of them
    Everywhere(String),
    /// By the top-level declaration that has the record, with or without its
    /// module in front, and under `_` that of all others
    ByDeclaration(BTreeMap<String, String>),
}

/// A top-level declaration that builds a record, by its module and its name
type Builder = (String, String);

/// How many of them a message names
const SHOWN_BUILDERS: usize = 30;

fn is_named(key: &str, (module, name): &Builder) -> bool {
    key == name || key.rsplit_once('.') == Some((module.as_str(), name.as_str()))
}

impl NewField {
    /// The code of the field in a record of a declaration
    fn value_in(&self, builder: &Builder) -> String {
        let given = match &self.value {
            Some(NewValue::Everywhere(code)) => Some(code),
            Some(NewValue::ByDeclaration(codes)) => codes
                .iter()
                .find(|(key, _)| is_named(key, builder))
                .map(|(_, code)| code)
                .or_else(|| codes.get("_")),
            None => None,
        };
        given.map_or_else(
            || format!("Debug.todo \"{}\"", self.name),
            |code| code.trim().to_string(),
        )
    }

    /// What is wrong with a value for a declaration that builds no record
    fn misplaced(&self, builders: &BTreeSet<Builder>, type_name: &str) -> Option<String> {
        let Some(NewValue::ByDeclaration(codes)) = &self.value else {
            return None;
        };
        let mut keys = codes.keys().filter(|key| *key != "_");
        let key = keys.find(|key| !builders.iter().any(|one| is_named(key, one)))?;
        let known = builders.iter().take(SHOWN_BUILDERS);
        let known: Vec<String> = known
            .map(|(module, name)| format!("{module}.{name}"))
            .collect();
        let more = if builders.len() > known.len() {
            ", …"
        } else {
            ""
        };
        Some(format!(
            "no record of {type_name} was found in {key}, which has a value for {}. They are in: {}{more}",
            self.name,
            known.join(", ")
        ))
    }
}

/// What adding a field changes
#[derive(Debug, Default)]
pub struct FieldAddition {
    pub changes: HashMap<Url, Vec<TextEdit>>,
    /// How many records and constructor calls get the field
    pub built: usize,
    /// The calls of the alias as a constructor that the field cannot be written into, and why there
    /// can be more records of the type
    pub unhandled: Vec<String>,
}

/// Where a file has a field
#[derive(Debug, Default)]
pub(super) struct FieldUses {
    /// The places that name it
    pub names: Vec<Point>,
    /// The calls of the constructor of its alias, which give it without its name
    pub constructors: Vec<Point>,
}

impl Workspace {
    /// Add fields at the end of the record type `type_name` of a file, and to
    /// each record of that type which the project builds. An `Err` says why
    /// nothing can be changed.
    pub fn add_fields(
        &self,
        uri: &Url,
        type_name: &str,
        fields: &[NewField],
    ) -> Result<FieldAddition, String> {
        let (tree, source) = self
            .parse_type(uri.as_str(), type_name)
            .ok_or("The file cannot be read as Elm")?;
        let record = record_type_of(tree.root_node(), &source, type_name)?;
        let held = field_types(record);
        let names: Vec<Node> = held
            .iter()
            .filter_map(|field| field.child_by_field_name("name"))
            .collect();
        let spelled: Vec<&str> = names
            .iter()
            .map(|name| &source[name.byte_range()])
            .collect();
        for (at, NewField { name, .. }) in fields.iter().enumerate() {
            if spelled.contains(&name.as_str()) {
                return Err(format!("{type_name} has a field {name} already"));
            }
            if fields[..at].iter().any(|before| before.name == *name) {
                return Err(format!("the field {name} is given twice"));
            }
        }
        let of_the_type: HashSet<&str> = spelled.iter().copied().collect();
        // `{ a | name : String }` can have others than those that it names
        let mut cursor = record.walk();
        let mut parts = record.children(&mut cursor);
        let is_open = parts.any(|part| part.kind() == "record_base_identifier");

        let mut added = FieldAddition::default();
        let types = fields.iter();
        let types = types.map(|field| format!("{} : {}", field.name, field.annotation.trim()));
        let in_the_type = with_items(record, held.last().copied(), &source, types);
        added.changes.insert(uri.clone(), vec![in_the_type]);

        // Every record of the type has all its fields, so any of them finds them all
        let has_many = !is_open && spelled.len() >= SEVERAL_FIELDS;
        let by_name = has_many.then(|| self.given_by_name(&spelled)).flatten();
        let is_told_by_name = by_name.is_some();
        let (known_name, found) = match by_name {
            Some(known) => known,
            None => {
                let files = self.files_with_each(&spelled);
                let in_files = names.iter().zip(files);
                let Some((known, _)) = in_files.min_by_key(|(_, files)| *files) else {
                    return Ok(added);
                };
                let place = to_position(known.start_position());
                let found = match self.field_references_at(uri, place) {
                    Some(Ok(found)) => {
                        added
                            .unhandled
                            .extend(found.doubt.map(|doubt| doubt.reason));
                        found.uses
                    }
                    // The compiler finds the records then, as it does those of a doubt
                    Some(Err(reason)) => {
                        added.unhandled.push(reason);
                        Vec::new()
                    }
                    None => Vec::new(),
                };
                (&source[known.byte_range()], found)
            }
        };
        let are_known = added.unhandled.is_empty();

        let mut builders: BTreeSet<Builder> = BTreeSet::new();
        for (file, uses) in self.uses_by_file(found, uri, type_name, held.len())? {
            let read = self.parse_wanted(file.as_str(), |code| {
                code.contains(known_name) || code.contains(type_name)
            });
            let Some((tree, source)) = read else {
                added.unhandled.push(format!("{file} could not be read"));
                continue;
            };
            let at = |place: Point| tree.root_node().descendant_for_point_range(place, place);
            // Code that takes any record with the field makes the field one with that of other types
            let is_of_the_type = |record: &Node| {
                // No other type has the name, and a record without another field has as many
                if is_told_by_name && fields_on_lines(*record, &source) == held.len() {
                    return true;
                }
                let fields = fields_built(*record).into_iter();
                let names = fields.filter_map(|field| field.child_by_field_name("name"));
                let mut names: HashSet<&str> =
                    names.map(|name| &source[name.byte_range()]).collect();
                if !is_open && !names.is_subset(&of_the_type) {
                    return false;
                }
                // The tree of a long file does not have all of them
                if source.len() > LONG_SOURCE {
                    names.extend(words(&source[record.byte_range()]));
                }
                of_the_type.is_subset(&names)
            };
            let module = self.get_module_name_from_uri(&file);
            let builder_at = |node: Node| (module.clone(), name_of_declaration(node, &source));
            let mut edits: Vec<TextEdit> = Vec::new();
            let built = uses.names.into_iter().filter_map(at);
            for record in built.filter_map(record_built_at).filter(is_of_the_type) {
                let builder = builder_at(record);
                let given = fields.iter().map(|field| {
                    let value = field.value_in(&builder);
                    let blank = if has_lines(&value) { "\n" } else { " " };
                    format!("{} ={blank}{value}", field.name)
                });
                let last = fields_built(record).last().copied();
                edits.push(with_items(record, last, &source, given));
                builders.insert(builder);
            }
            for place in uses.constructors {
                let Some(name) = at(place) else {
                    continue;
                };
                let builder = builder_at(name);
                let values: Vec<String> = fields
                    .iter()
                    .map(|field| field.value_in(&builder))
                    .collect();
                match with_arguments(name, held.len(), &source, &values) {
                    Some(edit) => {
                        edits.push(edit);
                        builders.insert(builder);
                    }
                    None => added.unhandled.push(self.place_of(&file, place, &source)),
                }
            }
            if !edits.is_empty() {
                added.built += edits.len();
                added.changes.entry(file).or_default().extend(edits);
            }
        }
        for wrong in fields
            .iter()
            .filter_map(|one| one.misplaced(&builders, type_name))
        {
            if are_known {
                return Err(wrong);
            }
            added.unhandled.push(wrong);
        }
        added.unhandled.sort();
        Ok(added)
    }

    /// The uses of a field in each file: those that were `found` by its name,
    /// and the calls of its record alias, which has so many fields
    pub(super) fn uses_by_file(
        &self,
        found: Vec<Location>,
        uri: &Url,
        type_name: &str,
        field_count: usize,
    ) -> Result<BTreeMap<Url, FieldUses>, String> {
        let mut by_file: BTreeMap<Url, FieldUses> = BTreeMap::new();
        for place in found {
            let uses = by_file.entry(place.uri).or_default();
            uses.names.push(to_point(place.range.start));
        }
        if field_count < MANY_FIELDS {
            for (file, places) in self.constructor_uses(uri, type_name)? {
                by_file.entry(file).or_default().constructors.extend(places);
            }
        }
        Ok(by_file)
    }

    /// The places in each file that name a record alias of a file as the
    /// constructor of its records. A type that is no such alias has none.
    pub(super) fn constructor_uses(
        &self,
        uri: &Url,
        type_name: &str,
    ) -> Result<Vec<(Url, Vec<Point>)>, String> {
        let module = self.get_module_name_from_uri(uri);
        if !self.is_record_alias(&module, type_name) {
            return Ok(Vec::new());
        }
        let constructor = Target {
            module: &module,
            name: type_name,
            namespace: Namespace::Constructor,
        };
        let uses = self.uses_of(&constructor);
        let uses = uses.map_err(|error| error.to_string())?.into_iter();
        let in_each = uses.map(|module| {
            let places = module
                .places
                .iter()
                .filter(|(_, is_declaration)| !is_declaration);
            let places = places.map(|(range, _)| to_point(range.start)).collect();
            (module.uri, places)
        });
        Ok(in_each.collect())
    }

    /// A name of a type's fields that no other record type of the project has,
    /// with the places where a record has a value for it. `None` where there is
    /// no such name among the longest ones, which few files have.
    ///
    /// The inference would type each value of each record that is linked to one
    /// of the type, which takes a second in a large project.
    fn given_by_name<'n>(&self, names: &[&'n str]) -> Option<(&'n str, Vec<Location>)> {
        let mut longest = names.to_vec();
        longest.sort_by_key(|name| Reverse(name.len()));
        longest.truncate(NAMES_TRIED);
        let names = Names::of(longest.iter().copied()).ok()?;
        let is_there = |_: &ElmModule, source: &str| names.is_any_in(source);
        let in_each = self.map_modules_naming(&names, Reading::Named, is_there, |module| {
            let counted = longest.iter().map(|name| declared_and_given(module, name));
            counted.collect::<Vec<_>>()
        });
        let in_each = in_each.ok()?;
        let declared = |at: usize| in_each.iter().map(|counted| counted[at].0).sum::<usize>();
        let at = (0..longest.len()).find(|at| declared(*at) == 1)?;
        let given = in_each
            .into_iter()
            .flat_map(|mut counted| counted.swap_remove(at).1);
        Some((longest[at], given.collect()))
    }

    /// How many files of the project have each of these names in their code.
    /// The project is read once for all, as a type can have thousands of fields.
    fn files_with_each(&self, names: &[&str]) -> Vec<usize> {
        let places = names.iter().enumerate();
        let place_of: HashMap<&str, usize> = places.map(|(at, name)| (*name, at)).collect();
        let texts: Vec<&Arc<str>> = self.sources.values().collect();
        let found = in_parallel(&texts, |text| {
            let words = code_of(text).into_iter().flat_map(words);
            let known = words.filter_map(|word| place_of.get(word).copied());
            known.collect::<HashSet<usize>>()
        });
        let mut files = vec![0; names.len()];
        for at in found.into_iter().flatten() {
            files[at] += 1;
        }
        files
    }

    /// A line of a file as a person finds it
    pub(super) fn place_of(&self, file: &Url, at: Point, source: &str) -> String {
        let file = name_of(&self.root_path, file);
        let line = source.lines().nth(at.row).unwrap_or("").trim();
        format!("{file}:{} `{line}`", at.row + 1)
    }
}

/// The record that a type alias stands for, or that the only variant of a type holds
pub(super) fn record_type_of<'t>(
    root: Node<'t>,
    source: &str,
    type_name: &str,
) -> Result<Node<'t>, String> {
    let mut cursor = root.walk();
    let declaration = root
        .children(&mut cursor)
        .filter(|child| matches!(child.kind(), "type_alias_declaration" | "type_declaration"))
        .find(|child| {
            child
                .child_by_field_name("name")
                .is_some_and(|name| &source[name.byte_range()] == type_name)
        })
        .ok_or(format!("The file declares no type {type_name}"))?;
    let mut records: Vec<Node> = Vec::new();
    outermost(declaration, "record_type", &mut records);
    match records[..] {
        [record] => Ok(record),
        [] => Err(format!("{type_name} is no record type")),
        _ => Err(format!(
            "{type_name} holds more than one record, so it is not clear which one gets the field"
        )),
    }
}

/// The fields of a record type
pub(super) fn field_types(record: Node) -> Vec<Node> {
    let mut cursor = record.walk();
    let fields = record
        .children(&mut cursor)
        .filter(|child| child.kind() == "field_type")
        .collect();
    fields
}

/// The nodes of a kind below a node, without those inside another one
fn outermost<'t>(node: Node<'t>, kind: &str, found: &mut Vec<Node<'t>>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == kind {
            found.push(child);
        } else {
            outermost(child, kind, found);
        }
    }
}

/// The record expression that has a value for the field whose name `name` is,
/// where it builds a record and does not update one
fn record_built_at(name: Node) -> Option<Node> {
    let field = name.parent().filter(|field| field.kind() == "field")?;
    let record = field.parent().filter(|it| it.kind() == "record_expr")?;
    record
        .child_by_field_name("baseRecord")
        .is_none()
        .then_some(record)
}

/// The fields of a record expression
fn fields_built(record: Node) -> Vec<Node> {
    let mut cursor = record.walk();
    let fields = record
        .children(&mut cursor)
        .filter(|child| child.kind() == "field")
        .collect();
    fields
}

/// How many record types in a module have a field of this name, and where its
/// records have a value for one
fn declared_and_given(module: &ModuleView, name: &str) -> (usize, Vec<Location>) {
    let root = module.tree.root_node();
    let (mut declared, mut given) = (0, Vec::new());
    for (start, _) in module.source.match_indices(name) {
        let place = start..start + name.len();
        let node = root.descendant_for_byte_range(place.start, place.end);
        let Some(node) = node.filter(|node| node.byte_range() == place) else {
            continue;
        };
        match node.parent().map(|holder| holder.kind()) {
            Some("field_type") => declared += 1,
            Some("field") => given.push(Location::new(module.uri.clone(), range_of(node))),
            _ => {}
        }
    }
    (declared, given)
}

/// How many fields a record has that begin their lines, by the commas that
/// stand below its first bracket
fn fields_on_lines(record: Node, source: &str) -> usize {
    let margin = format!("\n{}, ", " ".repeat(record.start_position().column));
    1 + source[record.byte_range()].matches(&margin).count()
}

/// The edit that puts items behind the last one of a record type or
/// expression: each on a line of its own where those that it has are
fn with_items(
    record: Node,
    last: Option<Node>,
    source: &str,
    items: impl Iterator<Item = String>,
) -> TextEdit {
    let (start, end) = (record.start_position(), record.end_position());
    let items = items.map(|item| with_margin(item.trim(), start.column + 4));
    let Some(last) = last else {
        // `{}`
        let inside = Range::new(
            to_position(Point::new(start.row, start.column + 1)),
            to_position(Point::new(end.row, end.column - 1)),
        );
        let items: Vec<String> = items.collect();
        return TextEdit::new(inside, format!(" {} ", items.join(", ")));
    };
    let column = (start.row < end.row).then_some(start.column);
    behind(last, column, source, items.map(|item| format!(", {item}")))
}

/// The edit that puts pieces of code behind a node, each on a line of its own
/// where they have a column
fn behind(
    node: Node,
    column: Option<usize>,
    source: &str,
    pieces: impl Iterator<Item = String>,
) -> TextEdit {
    let end = code_end(node);
    let (at, margin) = match column {
        Some(column) => (
            behind_the_line_comment(end, source),
            format!("\n{}", " ".repeat(column)),
        ),
        None => (end, String::new()),
    };
    let code = pieces.map(|piece| format!("{margin}{piece}")).collect();
    TextEdit::new(Range::new(to_position(at), to_position(at)), code)
}

/// The constructor that a name of an alias is in an expression
pub(super) fn constructor_at(name: Node) -> Option<Node> {
    std::iter::successors(Some(name), |node| node.parent()).find(|node| node.kind() == "value_expr")
}

/// The edit that gives a call of the alias as a constructor more arguments.
/// `None` where it is not called with all the others.
fn with_arguments(name: Node, held: usize, source: &str, values: &[String]) -> Option<TextEdit> {
    let constructor = constructor_at(name)?;
    let arguments = given_to(constructor);
    let last = arguments.last().filter(|_| arguments.len() == held)?;
    let before = arguments
        .len()
        .checked_sub(2)
        .map_or(constructor, |index| arguments[index]);
    let has_a_line = last.start_position().row > before.end_position().row;
    let column = match has_a_line {
        true => last.start_position().column,
        false => constructor.start_position().column + 4,
    };
    let arguments = values
        .iter()
        .map(|value| with_margin(&as_argument(value), column));
    let on_lines = has_a_line || values.iter().any(|value| has_lines(value));
    Some(match on_lines {
        true => behind(*last, Some(column), source, arguments),
        false => behind(*last, None, source, arguments.map(|one| format!(" {one}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{edited, long_module, project, thousands_of_fields, uri_of};
    use super::{NewField, NewValue, NAMES_TRIED};

    const POINT: &str = "module Point exposing (..)


type alias Point =
    { x : Int, y : Int }


type alias Other =
    { x : Int
    , y : Int
    }


origin : Point
origin =
    { x = 0, y = 0 }


other : Other
other =
    { x = 0, y = 0 }


moved : Point -> Point
moved point =
    { point | x = 1 }
";

    fn field(name: &str, annotation: &str, value: Option<&str>) -> NewField {
        NewField {
            name: name.to_string(),
            annotation: annotation.to_string(),
            value: value.map(|code| NewValue::Everywhere(code.to_string())),
        }
    }

    /// The files once the `Point` of the first one has another field, and what is unhandled
    fn with_label(value: &str, files: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
        let (dir, workspace) = project(files);
        let uri = uri_of(&dir, files[0].0);
        let label = field("label", "Maybe String", Some(value));
        let added = workspace.add_fields(&uri, "Point", &[label]).unwrap();
        let texts = files
            .iter()
            .map(|(name, _)| edited(&dir, &added.changes, name))
            .collect();
        (texts, added.unhandled)
    }

    #[test]
    fn a_field_goes_into_the_records_of_a_module_too_long_to_be_parsed_whole() {
        let mut fields = thousands_of_fields();
        let before = long_module(&fields);
        let (dir, workspace) = project(&[("Words.elm", &before)]);
        let label = field("label", "Maybe String", Some("Nothing"));
        let uri = uri_of(&dir, "Words.elm");
        let added = workspace.add_fields(&uri, "Words", &[label]).unwrap();
        fields.push(("label".to_string(), "Maybe String", "Nothing"));
        let after = edited(&dir, &added.changes, "Words.elm");
        assert!(after == long_module(&fields), "{:?}", added.changes);
        assert!(added.unhandled.is_empty(), "{:?}", added.unhandled);
    }

    #[test]
    fn a_type_of_many_fields_is_known_by_their_names() {
        let with_each = |says: &str| {
            let fields = (0..60).map(|at| format!("word{at:02} {says}"));
            format!("{{ {} }}", fields.collect::<Vec<_>>().join(", "))
        };
        let record = with_each("= 0");
        let words = format!(
            "module Words exposing (..)


type alias Words =
    {}


french : Words
french =
    {record}
",
            with_each(": Int")
        );
        let used = format!(
            "module Used exposing (..)

import Words


untyped =
    {record}


changed words =
    {{ words | word59 = 1 }}


small =
    {{ word59 = 0 }}
"
        );
        // The names that are looked for first, all of them in another type too
        let first: Vec<String> = (0..NAMES_TRIED).map(|at| format!("word{at:02}")).collect();
        let other = |names: &[String]| {
            let fields: Vec<String> = names.iter().map(|name| format!("{name} : Int")).collect();
            format!(
                "module Other exposing (..)\n\n\ntype alias Small =\n    {{ {} }}\n",
                fields.join(", ")
            )
        };
        let with_label = |files: &[(&str, &str)]| {
            let (dir, workspace) = project(files);
            let label = field("label", "Int", Some("1"));
            let uri = uri_of(&dir, "Words.elm");
            let added = workspace.add_fields(&uri, "Words", &[label]).unwrap();
            assert!(added.unhandled.is_empty(), "{:?}", added.unhandled);
            ["Words.elm", "Used.elm"].map(|name| edited(&dir, &added.changes, name))
        };
        let longer = |text: &str| {
            text.replace("word59 : Int }", "word59 : Int, label : Int }")
                .replace(
                    "word58 = 0, word59 = 0 }",
                    "word58 = 0, word59 = 0, label = 1 }",
                )
        };
        let files = [("Words.elm", &*words), ("Used.elm", &*used)];
        assert_eq!(with_label(&files), [longer(&words), longer(&used)]);
        // Another type can have some of the names. Where it has all that are
        // looked for, the types of the records tell.
        let with_other =
            |names: &[String]| with_label(&[files[0], files[1], ("Other.elm", &other(names))]);
        assert_eq!(with_other(&first[..3]), [longer(&words), longer(&used)]);
        assert_eq!(with_other(&first), [longer(&words), used.clone()]);
    }

    #[test]
    fn a_field_goes_into_the_type_and_into_what_builds_it() {
        let (texts, unhandled) = with_label("Nothing", &[("Point.elm", POINT)]);
        let expected = POINT
            .replacen(
                "{ x : Int, y : Int }",
                "{ x : Int, y : Int, label : Maybe String }",
                1,
            )
            .replacen("{ x = 0, y = 0 }", "{ x = 0, y = 0, label = Nothing }", 1);
        assert_eq!(texts, [expected]);
        assert!(unhandled.is_empty(), "{unhandled:?}");
    }

    #[test]
    fn a_field_goes_into_no_record_of_a_type_that_shares_code_with_its_own() {
        let shared = "


place =
    { x = 0, y = 0, name = \"here\" }


line =
    { x = 0 }


right : { a | x : Int } -> { a | x : Int }
right it =
    { it | x = it.x + 1 }


all =
    ( right origin, right place, right line )
";
        let point = format!("{POINT}{shared}");
        let (texts, unhandled) = with_label("Nothing", &[("Point.elm", &point)]);
        let expected = point
            .replacen("y : Int }", "y : Int, label : Maybe String }", 1)
            .replacen("{ x = 0, y = 0 }", "{ x = 0, y = 0, label = Nothing }", 1);
        assert_eq!(texts, [expected]);
        assert!(unhandled.is_empty(), "{unhandled:?}");

        // The records of a type that is open to other fields have these as well
        let open = "module Point exposing (..)


type alias Point a =
    { a | x : Int, y : Int }


named : Point { name : String }
named =
    { name = \"here\", x = 0, y = 0 }
";
        let (texts, _) = with_label("Nothing", &[("Point.elm", open)]);
        let expected = open
            .replace("y : Int }", "y : Int, label : Maybe String }")
            .replace("y = 0 }", "y = 0, label = Nothing }");
        assert_eq!(texts, [expected]);
    }

    #[test]
    fn a_field_goes_on_a_line_of_its_own_where_the_others_do() {
        let point = "module Point exposing (..)


type alias Point =
    { x : Int
    , y : Int -- up
    }
";
        let main = "module Main exposing (..)

import Point


points =
    [ { x = 1
      , y =
            2
      }
    , Point.Point 1 2
    , Point.Point
        1
        2
    ]


make =
    List.map2 Point.Point [ 1 ] [ 2 ]


all : List Point.Point
all =
    points
";
        let files = [("Point.elm", point), ("Main.elm", main)];
        let (texts, unhandled) = with_label("Just \"a\"", &files);
        assert_eq!(
            texts[0],
            point.replace("-- up", "-- up\n    , label : Maybe String")
        );
        assert_eq!(
            texts[1],
            main.replace(
                "            2\n",
                "            2\n      , label = Just \"a\"\n"
            )
            .replace("Point 1 2", "Point 1 2 (Just \"a\")")
            .replace(
                "        1\n        2\n",
                "        1\n        2\n        (Just \"a\")\n"
            )
        );
        assert_eq!(
            unhandled,
            ["src/Main.elm:19 `List.map2 Point.Point [ 1 ] [ 2 ]`"]
        );
    }

    #[test]
    fn the_lines_of_a_value_stand_behind_what_they_belong_to() {
        let point = format!("{POINT}\n\nmade =\n    Point 1 2\n");
        let value = "Just\n    \"\"\"a\n b\"\"\"";
        let (texts, _) = with_label(value, &[("Point.elm", &point)]);
        // Those of the string are what it says
        let written = "Just\n            \"\"\"a\n b\"\"\"";
        let margin = " ".repeat(8);
        let expected = point
            .replacen("y : Int }", "y : Int, label : Maybe String }", 1)
            .replacen(
                "y = 0 }",
                &format!("y = 0, label =\n{margin}{written} }}"),
                1,
            )
            .replace("Point 1 2", &format!("Point 1 2\n{margin}({written})"));
        assert_eq!(texts, [expected]);
    }

    #[test]
    fn a_field_is_not_added_twice() {
        let (dir, workspace) = project(&[("Point.elm", POINT)]);
        let uri = uri_of(&dir, "Point.elm");
        let refused = |type_name: &str, names: &[&str]| {
            let fields: Vec<NewField> = names.iter().map(|name| field(name, "Int", None)).collect();
            workspace.add_fields(&uri, type_name, &fields).unwrap_err()
        };
        assert_eq!(refused("Point", &["x"]), "Point has a field x already");
        assert_eq!(refused("Point", &["z", "z"]), "the field z is given twice");
        assert_eq!(refused("Line", &["x"]), "The file declares no type Line");
    }

    #[test]
    fn several_fields_go_in_together_each_with_the_value_of_its_declaration() {
        let words = "module Words exposing (..)


type alias Words =
    { yes : String
    , no : String
    }


english : Words
english =
    { yes = \"Yes\"
    , no = \"No\"
    }


all : List Words
all =
    [ english, Words \"Oui\" \"Non\" ]
";
        let main = "module Main exposing (..)

import Words


german =
    { yes = \"Ja\", no = \"Nein\" }


all : List Words.Words
all =
    [ german ]
";
        let (dir, workspace) = project(&[("Words.elm", words), ("Main.elm", main)]);
        let uri = uri_of(&dir, "Words.elm");
        let late = |last: &str| {
            let codes = [
                ("english", "\"Late\""),
                ("Main.german", "\"Spät\""),
                (last, "\"?\""),
            ];
            let codes = codes.map(|(name, code)| (name.to_string(), code.to_string()));
            let late = NewField {
                value: Some(NewValue::ByDeclaration(codes.into())),
                ..field("late", "String", None)
            };
            [late, field("open", "Maybe Bool", None)]
        };
        let added = workspace.add_fields(&uri, "Words", &late("_")).unwrap();
        assert_eq!(added.built, 3);
        let in_type = "    , no : String\n    , late : String\n    , open : Maybe Bool\n";
        let in_english =
            "    , no = \"No\"\n    , late = \"Late\"\n    , open = Debug.todo \"open\"\n";
        let expected = words
            .replace("    , no : String\n", in_type)
            .replace("    , no = \"No\"\n", in_english)
            .replace("\"Non\" ]", "\"Non\" \"?\" (Debug.todo \"open\") ]");
        assert_eq!(edited(&dir, &added.changes, "Words.elm"), expected);
        let expected = main.replace(
            "\"Nein\" }",
            "\"Nein\", late = \"Spät\", open = Debug.todo \"open\" }",
        );
        assert_eq!(edited(&dir, &added.changes, "Main.elm"), expected);

        let refused = workspace.add_fields(&uri, "Words", &late("Main.french"));
        assert_eq!(
            refused.unwrap_err(),
            "no record of Words was found in Main.french, which has a value for late. They are in: Main.german, Words.all, Words.english"
        );
    }
}
