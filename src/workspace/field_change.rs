//! Changing the type of a record field, with its name where that changes too.

use lsp_types::{self as lsp, Location, TextEdit, Url};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use tree_sitter::{Node, Point};

use super::brackets::{given_to, in_place_of};
use super::declarations::in_lines;
use super::field_addition::{constructor_at, field_types, record_type_of};
use super::field_operations::free_names;
use super::replacements::{in_one_line, NestedEdits, Replacements};
use super::variant_operations::{code_before, code_behind, code_bytes, Stretch};
use super::Workspace;
use crate::field_inference::Found;
use crate::parser::to_position;

/// What becomes of a field
#[derive(Debug, Clone, Default)]
pub struct FieldChange {
    /// Its new name
    pub name: Option<String>,
    /// Its new type
    pub annotation: Option<String>,
    /// What takes the place of the code that records give for it
    pub values: Replacements,
    /// What takes the place of the code that reads it
    pub reads: Replacements,
}

impl FieldChange {
    /// Whether the field only gets another name
    fn is_a_new_name(&self) -> bool {
        self.annotation.is_none() && self.values.is_empty() && self.reads.is_empty()
    }

    /// Whether the field has something else in it everywhere, and not only where some code stands
    fn is_everywhere(&self) -> bool {
        self.annotation.is_some() || self.values.has_template() || self.reads.has_template()
    }
}

#[derive(Debug, Default)]
pub struct FieldChanged {
    pub changes: HashMap<Url, Vec<TextEdit>>,
    /// How many records got one of the given values
    pub replaced: usize,
    /// How much of the code that reads it was changed as the caller said
    pub reread: usize,
    /// The code that somebody has to look at, because the type or the value it was written for is
    /// another now
    pub places: Vec<FieldPlace>,
    /// Why there can be records of the type that it did not find. The compiler finds them.
    pub doubt: Option<String>,
}

/// Code that gives a field its value, or that reads it
#[derive(Debug, Clone, PartialEq)]
pub struct FieldPlace {
    pub uri: Url,
    pub range: lsp::Range,
    pub gives: bool,
}

/// What stands at a place that names a field
enum Role<'t> {
    /// The type of the field in a record type
    Declares(Node<'t>),
    /// The code that a record gives for it
    Gives(Node<'t>),
    Reads(Node<'t>),
    /// A pattern that makes a variable of it
    Binds,
}

impl Workspace {
    /// Change a field of the record type `type_name` of a file, in the type and
    /// wherever a record of that type has it. An `Err` says why nothing can be
    /// changed.
    pub fn change_field(
        &self,
        uri: &Url,
        type_name: &str,
        field: &str,
        change: &FieldChange,
    ) -> Result<FieldChanged, String> {
        let (tree, source) = self
            .parse_type(uri.as_str(), type_name)
            .ok_or("The file cannot be read as Elm")?;
        let record = record_type_of(tree.root_node(), &source, type_name)?;
        let (index, name, annotation) = declared_in(record, &source, field)
            .map_err(|names| format!("{type_name} has no field {field}. It has: {names}"))?;
        let before = in_one_line(&source[annotation.byte_range()]);

        let at = to_position(name.start_position());
        let found = match &change.name {
            Some(new_name) => self.rename_field_at(uri, at, new_name),
            None => self.field_references_at(uri, at),
        };
        let found = found.ok_or(format!("The server cannot tell the records with {field}"))??;
        if change.annotation.is_none() {
            self.finds_all_of(&found, uri, type_name, field, change)?;
        }

        let mut changed = FieldChanged {
            doubt: found.doubt.map(|doubt| doubt.reason),
            ..FieldChanged::default()
        };
        let field_count = field_types(record).len();
        for (file, uses) in self.uses_by_file(found.uses, uri, type_name, field_count)? {
            let is_wanted = |code: &str| code.contains(field) || code.contains(type_name);
            let (tree, source) = self
                .parse_wanted(file.as_str(), is_wanted)
                .ok_or(format!("{file} could not be read"))?;
            let root = tree.root_node();
            let at = |place: Point| root.descendant_for_point_range(place, place);
            let names = uses.names.into_iter().filter_map(at).collect();
            let constructors = uses.constructors.into_iter().filter_map(at);
            let constructors = constructors.filter_map(constructor_at).collect();
            let uses = Uses::of(names, constructors, index, &source, change);
            let (edits, asked) = uses.rewritten(&before, &mut changed);
            changed.places.extend(asked.iter().map(|it| FieldPlace {
                uri: file.clone(),
                range: it.code.range(),
                gives: it.gives,
            }));
            let edits = in_lines(&source, edits.into_edits())?;
            if !edits.is_empty() {
                changed.changes.insert(file, edits);
            }
        }
        Ok(changed)
    }

    /// An `Err` where the values would change in a part of the records only.
    /// With the type that the field has now, the compiler finds none of the others.
    fn finds_all_of(
        &self,
        found: &Found<Vec<Location>>,
        uri: &Url,
        type_name: &str,
        field: &str,
        change: &FieldChange,
    ) -> Result<(), String> {
        let stays = format!(
            "The compiler would not find it either, as the type of {field} stays. Write that code \
             in another way first, or give the field a new type too"
        );
        // It finds what has the old name
        if let Some(doubt) = found.doubt.as_ref().filter(|_| change.name.is_none()) {
            return Err(format!("{}. {stays}", doubt.reason));
        }
        for place in found.uses.iter().filter(|_| !change.values.is_empty()) {
            let module_name = self.get_module_name_from_uri(&place.uri);
            let module = self.modules.get(&module_name);
            let mut symbols = module.iter().flat_map(|module| &module.symbols);
            let alias = symbols.find(|it| {
                let (start, end) = (it.range.start, it.range.end);
                it.is_record_alias && start <= place.range.start && place.range.end <= end
            });
            let is_here = place.uri == *uri;
            let Some(alias) = alias.filter(|alias| !is_here || alias.name != type_name) else {
                continue;
            };
            let calls = self.constructor_uses(&place.uri, &alias.name)?;
            if calls.iter().any(|(_, places)| !places.is_empty()) {
                let name = match is_here {
                    true => alias.name.clone(),
                    false => format!("{module_name}.{}", alias.name),
                };
                return Err(format!(
                    "{name} is an alias of the same record, and a call of it gives {field} too. {stays}"
                ));
            }
        }
        Ok(())
    }
}

/// The field of a record type with this name: its place among them, its name
/// and its type. An `Err` has the names that there are.
fn declared_in<'t>(
    record: Node<'t>,
    source: &str,
    field: &str,
) -> Result<(usize, Node<'t>, Node<'t>), String> {
    let mut names = Vec::new();
    for one in field_types(record) {
        let part = |part: &str| one.child_by_field_name(part);
        let Some((name, annotation)) = part("name").zip(part("typeExpression")) else {
            continue;
        };
        if &source[name.byte_range()] == field {
            return Ok((names.len(), name, annotation));
        }
        names.push(&source[name.byte_range()]);
    }
    Err(names.join(", "))
}

/// Code that somebody has to look at
struct Asked<'t> {
    code: Stretch<'t>,
    /// Whether it gives the field its value
    gives: bool,
}

/// The uses of the field in one file
struct Uses<'t, 'a> {
    source: &'a str,
    change: &'a FieldChange,
    names: Vec<Node<'t>>,
    /// The types of the field in record types
    declared: Vec<Node<'t>>,
    /// The code that gives it or reads it, what lies in other such code before that
    code: Vec<(Node<'t>, bool)>,
    /// The calls of the constructor that leave the field to a later one
    without: Vec<Stretch<'t>>,
    /// The bytes of the code that reads it
    reads: HashSet<Range<usize>>,
}

impl<'t, 'a> Uses<'t, 'a> {
    /// The uses by the names of the field, and by the constructors that take it at this place
    fn of(
        names: Vec<Node<'t>>,
        constructors: Vec<Node<'t>>,
        index: usize,
        source: &'a str,
        change: &'a FieldChange,
    ) -> Self {
        let mut declared = Vec::new();
        let mut code = Vec::new();
        let mut without = Vec::new();
        for name in &names {
            match role_of(*name) {
                Role::Declares(written) => declared.push(written),
                Role::Gives(given) => code.push((given, true)),
                Role::Reads(read) => code.push((read, false)),
                Role::Binds => {}
            }
        }
        for constructor in constructors {
            let given = given_to(constructor);
            match given.get(index) {
                Some(given) => code.push((*given, true)),
                None => without.push(Stretch(constructor, *given.last().unwrap_or(&constructor))),
            }
        }
        code.sort_by_key(|(code, gives)| (code_bytes(*code).len(), code.start_byte(), *gives));
        code.dedup();
        let reads = code.iter().filter(|(_, gives)| !gives);
        let reads = reads.map(|(code, _)| code_bytes(*code)).collect();
        Uses {
            source,
            change,
            names,
            declared,
            code,
            without,
            reads,
        }
    }

    /// What the change makes of the file, and the code that somebody has to
    /// look at, in its order
    fn rewritten(&self, before: &str, changed: &mut FieldChanged) -> (NestedEdits, Vec<Asked<'t>>) {
        let mut edits = self.edits_of_the_declaration(before);
        if self.change.is_a_new_name() {
            return (edits, Vec::new());
        }

        let without = self.without.iter().map(|code| Asked {
            code: *code,
            gives: true,
        });
        let mut asked: Vec<Asked> = without.collect();
        for (code, gives) in &self.code {
            if self.keeps_the_new_type(*code, *gives) {
                continue;
            }
            let bytes = code_bytes(*code);
            let written = edits.written(self.source, &bytes);
            let (instead, count) = match gives {
                true => (&self.change.values, &mut changed.replaced),
                false => (&self.change.reads, &mut changed.reread),
            };
            // A template would go around code in it that is still to be told, and hide that
            let is_in_it = |it: &Asked| bytes.contains(&it.code.bytes().start);
            let is_known = instead.given_for(self.text(*code)).is_some();
            let new = match gives {
                _ if !is_known && asked.iter().any(is_in_it) => None,
                true => self.instead_of(*code, &written, instead),
                false => self.read_as_before(*code, &written),
            };
            match new {
                Some(new) => {
                    asked.retain(|it| !is_in_it(it));
                    edits.replace(bytes, new);
                    *count += 1;
                }
                None => {
                    // What a read is compared with is of the type of before as well
                    let compared = self.comparison_of(*code).filter(|_| !gives);
                    let (first, last) = compared.unwrap_or((*code, *code));
                    asked.push(Asked {
                        code: Stretch(first, last),
                        gives: *gives,
                    });
                }
            }
        }
        let asked = match self.change.is_everywhere() {
            true => each_once(asked),
            false => Vec::new(),
        };
        (edits, asked)
    }

    /// The edits that give the field its new name everywhere, and its new type
    fn edits_of_the_declaration(&self, before: &str) -> NestedEdits {
        let mut edits = NestedEdits::default();
        if let Some(new_name) = &self.change.name {
            for name in &self.names {
                edits.replace(name.byte_range(), new_name.clone());
            }
        }
        if let Some(annotation) = &self.change.annotation {
            // A record type that stands for the same records changes along
            let declared = self.declared.iter();
            for written in declared.filter(|it| in_one_line(self.text(**it)) == before) {
                edits.replace(code_bytes(*written), annotation.trim().to_string());
            }
        }
        edits
    }

    /// The comparison that code is one side of, by its first and its last node:
    /// of `x.kind == a ++ b && c` what is in front of the `&&`. None where the
    /// code is only a part of its side.
    fn comparison_of(&self, code: Node<'t>) -> Option<(Node<'t>, Node<'t>)> {
        let joins = |operator: &Node| matches!(self.text(*operator), "&&" | "||" | "|>" | "<|");
        let compares =
            |operator: &Node| matches!(self.text(*operator), "==" | "/=" | "<" | ">" | "<=" | ">=");
        let ends = |operator: Option<Node>| operator.is_none_or(|operator| joins(&operator));
        // The last node of the side of an operator that `next` leads away from it
        let side = |operator: Node<'t>, next: fn(Node<'t>) -> Option<Node<'t>>| {
            std::iter::successors(next(operator), |node| {
                next(*node)
                    .filter(|operator| !joins(operator))
                    .and_then(next)
            })
            .last()
        };
        let (before, behind) = (code_before(code), code_behind(code));
        if let Some(operator) = behind.filter(compares).filter(|_| ends(before)) {
            return Some((code, side(operator, code_behind)?));
        }
        let operator = before.filter(compares).filter(|_| ends(behind))?;
        Some((side(operator, code_before)?, code))
    }

    fn text(&self, code: Node) -> &'a str {
        &self.source[code_bytes(code)]
    }

    /// What takes the place of a piece of code
    fn instead_of(&self, code: Node, written: &str, by: &Replacements) -> Option<String> {
        let new = by.of(self.text(code), written, code.start_position().column)?;
        Some(in_place_of(code, self.source, &new))
    }

    /// The code that has the value of before from the field with its new type
    fn read_as_before(&self, read: Node, written: &str) -> Option<String> {
        let reads = &self.change.reads;
        let code = self.text(read);
        let is_accessor = read.kind() == "field_accessor_function_expr";
        if is_accessor && reads.given_for(code).is_none() {
            let code_of_reads: Vec<&str> = reads.new_code().collect();
            let taken = format!("{}\n{}", self.source, code_of_reads.join("\n"));
            let it = free_names(&["it".to_string()], &taken).remove(0);
            let function = format!("(\\{it} -> ");
            let column = read.start_position().column + function.len();
            let body = reads.of(code, &format!("{it}{written}"), column)?;
            return Some(format!("{function}{body})"));
        }
        self.instead_of(read, written, reads)
    }

    /// Whether code is right with the new type of the field as it is, because
    /// the field gives it to the same field of a record, or because both sides
    /// of a comparison are the field
    fn keeps_the_new_type(&self, code: Node<'t>, gives: bool) -> bool {
        let is_read = |code: Node| self.reads.contains(&code_bytes(code));
        if gives {
            return is_read(code);
        }
        let given =
            |(other, gives): &(Node, bool)| *gives && code_bytes(*other) == code_bytes(code);
        // Of `x.kind == y.kind + 1` the second side is not the field
        let is_of_two_reads = |(first, last): (Node<'t>, Node<'t>)| {
            let operator = first.next_named_sibling();
            let is_equality = operator.is_some_and(|it| matches!(self.text(it), "==" | "/="));
            is_equality
                && operator.and_then(|it| it.next_named_sibling()) == Some(last)
                && is_read(first)
                && is_read(last)
        };
        self.code.iter().any(given) || self.comparison_of(code).is_some_and(is_of_two_reads)
    }
}

/// The questions in their order, with one about code that gives the field and
/// reads it, or reads it again
fn each_once(mut asked: Vec<Asked>) -> Vec<Asked> {
    asked.sort_by_key(|it| {
        let bytes = it.code.bytes();
        (bytes.start, Reverse(bytes.end), !it.gives)
    });
    let mut read_until = 0;
    asked.retain(|it| {
        let bytes = it.code.bytes();
        let is_apart = it.gives || bytes.start >= read_until;
        read_until = read_until.max(bytes.end);
        is_apart
    });
    asked
}

fn role_of(name: Node) -> Role {
    let Some(parent) = name.parent() else {
        return Role::Binds;
    };
    let part = |part: &str| parent.child_by_field_name(part);
    match parent.kind() {
        "field_type" => part("typeExpression").map_or(Role::Binds, Role::Declares),
        "field" => part("expression").map_or(Role::Binds, Role::Gives),
        "field_access_expr" | "field_accessor_function_expr" => Role::Reads(parent),
        "lower_pattern" => Role::Binds,
        // A variable that a pattern made of the field
        _ => std::iter::successors(Some(parent), |node| node.parent())
            .take(2)
            .find(|node| matches!(node.kind(), "value_expr" | "record_base_identifier"))
            .map_or(Role::Binds, Role::Reads),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{edited, project, uri_of};
    use super::{FieldChange, FieldPlace, Replacements};

    const BADGE: &str = "module Badge exposing (..)


type Shape
    = Round
    | Square


type alias Config =
    { rounded : Int, label : String }


view : Config -> String
view config =
    case config.rounded of
        1 ->
            \"round\"

        _ ->
            config.label
";

    const PAGE: &str = "module Page exposing (..)

import Badge


badges wide =
    [ Badge.view { rounded = 1, label = \"a\" }
    , Badge.view { label = \"b\", rounded = 0 }
    , Badge.view { rounded = wide, label = \"c\" }
    ]


other =
    { rounded = 1 }
";

    fn change(name: Option<&str>) -> FieldChange {
        FieldChange {
            name: name.map(str::to_string),
            annotation: Some("Shape".to_string()),
            values: [("1", "Badge.Round"), ("0", "Badge.Square")].into(),
            ..FieldChange::default()
        }
    }

    /// The code of the places, with whether it gives the field
    fn code_of(
        places: &[FieldPlace],
        text_of: impl Fn(&FieldPlace) -> &'static str,
    ) -> Vec<(&'static str, bool)> {
        let places = places.iter();
        places
            .map(|place| {
                let line = text_of(place).lines().nth(place.range.start.line as usize);
                let (start, end) = (place.range.start.character, place.range.end.character);
                (&line.unwrap()[start as usize..end as usize], place.gives)
            })
            .collect()
    }

    /// A module with this change of a field of its own, and the code that is asked about
    fn changed(
        source: &'static str,
        type_name: &str,
        field: &str,
        change: FieldChange,
    ) -> (String, Vec<(&'static str, bool)>) {
        let file = format!("{}.elm", source.split(' ').nth(1).unwrap());
        let (dir, workspace) = project(&[(&file, source)]);
        let changed = workspace.change_field(&uri_of(&dir, &file), type_name, field, &change);
        let changed = changed.unwrap();
        let places = code_of(&changed.places, |_| source);
        (edited(&dir, &changed.changes, &file), places)
    }

    #[test]
    fn a_field_gets_another_type_and_the_code_for_it_is_asked_about() {
        let (dir, workspace) = project(&[("Badge.elm", BADGE), ("Page.elm", PAGE)]);
        let changed = workspace
            .change_field(
                &uri_of(&dir, "Badge.elm"),
                "Config",
                "rounded",
                &change(None),
            )
            .unwrap();
        assert_eq!(
            edited(&dir, &changed.changes, "Badge.elm"),
            BADGE.replace("rounded : Int", "rounded : Shape")
        );
        assert_eq!(
            edited(&dir, &changed.changes, "Page.elm"),
            PAGE.replacen("rounded = 1", "rounded = Badge.Round", 1)
                .replace("rounded = 0", "rounded = Badge.Square")
        );
        assert_eq!(changed.replaced, 2);

        let text_of = |place: &FieldPlace| match place.uri.path().ends_with("Page.elm") {
            true => PAGE,
            false => BADGE,
        };
        let places = code_of(&changed.places, text_of);
        assert_eq!(places, [("config.rounded", false), ("wide", true)]);
    }

    #[test]
    fn code_that_gives_a_field_and_reads_it_is_asked_about_once() {
        const STEP: &str = "module Step exposing (..)


type alias Step =
    { at : Int }


next : Step -> Step
next step =
    { step | at = step.at + 1 }


show : Step -> Int
show step =
    step.at
";
        let (_, places) = changed(STEP, "Step", "at", change(None));
        assert_eq!(places, [("step.at + 1", true), ("step.at", false)]);
    }

    #[test]
    fn a_comparison_with_the_field_is_asked_about_as_a_whole() {
        const STEP: &str = "module Step exposing (..)


type alias Step =
    { at : Int }


places : Step -> Int -> List Bool
places step n =
    [ step.at == 1 && n > 2, n /= step.at + 1, not (n + 1 == step.at), step.at > abs step.at || n > 1 ]
        ++ [ step.at == {- now -} 1, step.at {- now -} == 1 && n > 2 ]
";
        let (_, places) = changed(STEP, "Step", "at", change(None));
        // One that is only a part of its side is asked about alone
        let compared = [
            "step.at == 1",
            "step.at",
            "n + 1 == step.at",
            "step.at > abs step.at",
            "step.at == {- now -} 1",
            "step.at {- now -} == 1",
        ];
        assert_eq!(places, compared.map(|code| (code, false)));
    }

    #[test]
    fn a_field_gets_another_name_along() {
        let (dir, workspace) = project(&[("Badge.elm", BADGE), ("Page.elm", PAGE)]);
        let changed = workspace
            .change_field(
                &uri_of(&dir, "Badge.elm"),
                "Config",
                "rounded",
                &change(Some("shape")),
            )
            .unwrap();
        assert_eq!(
            edited(&dir, &changed.changes, "Badge.elm"),
            BADGE
                .replace("rounded : Int", "shape : Shape")
                .replace("config.rounded", "config.shape")
        );
        assert_eq!(
            edited(&dir, &changed.changes, "Page.elm"),
            PAGE.replacen("rounded = 1", "shape = Badge.Round", 1)
                .replace("rounded = 0", "shape = Badge.Square")
                .replace("rounded = wide", "shape = wide")
        );
        assert_eq!(changed.places.len(), 2);
    }

    #[test]
    fn a_template_goes_around_every_value_and_every_read_of_a_field() {
        const LEASE: &str = "module Lease exposing (..)


type Id
    = Id Int


type alias Lease =
    { id : Int, name : String }


make : Int -> Lease
make number =
    { id = number, name = \"a\" }


first : Lease
first =
    { id = 0, name = \"b\" }


next : Lease -> Lease
next lease =
    { lease | id = lease.id + 1 }


copy : Lease -> Lease -> Lease
copy lease other =
    { lease | id = other.id }


same : Lease -> Lease -> Bool
same one other =
    one.id == other.id


ids : List Lease -> List Int
ids leases =
    each .id leases


each : (Lease -> Int) -> List Lease -> List Int
each toId leases =
    []


show : Lease -> String
show lease =
    String.fromInt lease.id ++ lease.name


double : Lease -> Int
double { id } =
    id * 2
";
        let (dir, workspace) = project(&[("Lease.elm", LEASE)]);
        let wrapped = FieldChange {
            name: Some("key".to_string()),
            annotation: Some("Id".to_string()),
            values: [("0", "none"), ("_", "Id _")].into(),
            reads: [("_", "number _")].into(),
        };
        let uri = uri_of(&dir, "Lease.elm");
        let changed = workspace.change_field(&uri, "Lease", "id", &wrapped);
        let changed = changed.unwrap();
        let expected = LEASE
            .replace("{ id : Int", "{ key : Id")
            .replace("id = number", "key = Id number")
            .replace("id = 0", "key = none")
            .replace("id = lease.id + 1", "key = Id (number lease.key + 1)")
            .replace("id = other.id", "key = other.key")
            .replace("one.id == other.id", "one.key == other.key")
            .replace("each .id", "each (\\it -> number it.key)")
            .replace("fromInt lease.id", "fromInt (number lease.key)");
        let text = edited(&dir, &changed.changes, "Lease.elm");
        let (until_double, double) = text.split_at(text.find("double :").unwrap());
        assert_eq!(
            until_double,
            &expected[..expected.find("double :").unwrap()]
        );
        assert_eq!(
            double,
            "double : Lease -> Int\ndouble { key } =\n    number key * 2\n"
        );
        assert_eq!(
            (changed.replaced, changed.reread, changed.places.len()),
            (3, 4, 0)
        );
    }

    #[test]
    fn a_field_that_is_not_there_is_refused() {
        let (dir, workspace) = project(&[("Badge.elm", BADGE)]);
        let refused = workspace
            .change_field(&uri_of(&dir, "Badge.elm"), "Config", "wide", &change(None))
            .unwrap_err();
        assert_eq!(refused, "Config has no field wide. It has: rounded, label");
    }

    const ITEM: &str = "module Item exposing (..)


type alias Item =
    { name : String, id : Int }


first =
    Item \"a\" 1


second =
    \"b\" |> Item \"c\"


named : List String -> Item -> ( List Int -> List Item, Item, Item )
named names other =
    ( List.map2 Item names, Item \"d\" (other.id + 1), Item \"e\" other.id )


isNext : Item -> Item -> Bool
isNext one other =
    one.id == other.id + 1


next : Item -> Item
next item =
    { item | id = item.id + 1 }
";

    fn item_with(change: FieldChange) -> (String, Vec<(&'static str, bool)>) {
        changed(ITEM, "Item", "id", change)
    }

    #[test]
    fn the_constructor_of_the_alias_gives_the_field_too() {
        let (text, places) = item_with(FieldChange {
            annotation: Some("Id".to_string()),
            values: [("_", "Id _")].into(),
            reads: [("_", "number _")].into(),
            ..FieldChange::default()
        });
        let expected = ITEM
            .replace("id : Int", "id : Id")
            .replace("Item \"a\" 1", "Item \"a\" (Id 1)")
            .replace("(other.id + 1)", "(Id (number other.id + 1))")
            .replace(
                "one.id == other.id + 1",
                "number one.id == number other.id + 1",
            )
            .replace("item.id + 1", "Id (number item.id + 1)");
        assert_eq!(text, expected);
        // Nobody knows what a later call gives
        assert_eq!(places, [("Item \"c\"", true), ("Item", true)]);
    }

    #[test]
    fn a_template_does_not_go_around_a_read_that_is_asked_about() {
        let with = |values: Replacements| {
            item_with(FieldChange {
                annotation: Some("Id".to_string()),
                values,
                ..FieldChange::default()
            })
        };
        let compared = ("one.id == other.id + 1", false);
        let partial = [("Item \"c\"", true), ("Item", true)];

        let (text, places) = with([("_", "Id _")].into());
        let expected = ITEM
            .replace("id : Int", "id : Id")
            .replace("Item \"a\" 1", "Item \"a\" (Id 1)");
        assert_eq!(text, expected);
        let of_reads = [("(other.id + 1)", true), compared, ("item.id + 1", true)];
        assert_eq!(places, [&partial[..], &of_reads[..]].concat());

        // Code that is given for all of it says what becomes of the read as well
        let (text, places) = with([("_", "Id _"), ("item.id + 1", "after item.id")].into());
        assert_eq!(text, expected.replace("item.id + 1", "after item.id"));
        assert_eq!(places, [&partial[..], &of_reads[..2]].concat());
    }

    #[test]
    fn values_do_not_change_in_a_part_of_the_records_only() {
        let with = |code: &str, annotation: Option<&str>| {
            let source = format!(
                "module Item exposing (..)\n\nimport Far\n\n\ntype alias Item =\n    \
                 {{ kind : Int }}\n\n\ntype alias Other =\n    {{ kind : Int }}\n\n\n{code}\n"
            );
            let (dir, workspace) = project(&[("Item.elm", &source)]);
            let change = FieldChange {
                annotation: annotation.map(str::to_string),
                values: [("_", "_ * 10")].into(),
                ..FieldChange::default()
            };
            let uri = uri_of(&dir, "Item.elm");
            let changed = workspace.change_field(&uri, "Item", "kind", &change);
            changed.map(|_| ()).err().unwrap_or_default()
        };
        let by_another_alias = "one : Item\none =\n    Other 1";
        let why = with(by_another_alias, None);
        assert!(
            why.starts_with("Other is an alias of the same record"),
            "{why}"
        );
        // The compiler finds a value of another type
        assert_eq!(with(by_another_alias, Some("Float")), "");

        // No module of the project is called Far
        let untold = "kindOf : Item -> Int\nkindOf item =\n    (Far.same item).kind";
        let why = with(untold, None);
        assert!(why.contains("as the type of kind stays"), "{why}");
        assert_eq!(with(untold, Some("Float")), "");
        assert_eq!(with("one : Item\none =\n    { kind = 1 }", None), "");
    }

    #[test]
    fn an_alias_of_the_same_name_in_another_module_is_another_one() {
        let of_this = "module Item exposing (..)\n\n\ntype alias Item =\n    { kind : Int }\n";
        let of_the_other = "module Other exposing (..)\n\nimport Item\n\n\ntype alias Item =\n    \
                            { kind : Int }\n\n\none : Item.Item\none =\n    Item 1\n";
        let (dir, workspace) = project(&[("Item.elm", of_this), ("Other.elm", of_the_other)]);
        let change = FieldChange {
            values: [("_", "_ * 10")].into(),
            ..FieldChange::default()
        };
        let changed = workspace.change_field(&uri_of(&dir, "Item.elm"), "Item", "kind", &change);
        let why = changed.err().unwrap();
        assert!(
            why.starts_with("Other.Item is an alias of the same record"),
            "{why}"
        );
    }

    #[test]
    fn the_lines_of_a_function_that_reads_the_field_stand_behind_its_arrow() {
        let source = "module Item exposing (..)\n\n\ntype alias Item =\n    { id : Int }\n\n\n\
                      idOf : Item -> Int\nidOf =\n    .id\n";
        let change = FieldChange {
            reads: [("_", "let\n    id =\n        _\nin\nid")].into(),
            ..FieldChange::default()
        };
        let (text, _) = changed(source, "Item", "id", change);
        let margin = format!("\n{}", " ".repeat("    (\\it -> ".len()));
        let read = ["let", "    id =", "        it.id", "in", "id"].join(&margin);
        assert_eq!(text, source.replace(".id", &format!("(\\it -> {read})")));
    }

    #[test]
    fn the_lines_of_new_code_stand_behind_its_place() {
        let (text, _) = item_with(FieldChange {
            values: [("1", "let\n    ten =\n        10\nin\nten")].into(),
            ..FieldChange::default()
        });
        let line = ITEM.lines().find(|line| line.ends_with("\"a\" 1"));
        let margin = " ".repeat(line.unwrap().len() - 1);
        let lines = ["(let", "    ten =", "        10", "in", "ten)"];
        assert_eq!(
            text,
            ITEM.replace(
                "\"a\" 1",
                &format!("\"a\" {}", lines.join(&format!("\n{margin}")))
            )
        );
    }

    #[test]
    fn values_change_without_another_type() {
        // Only what is named has another value
        let (text, places) = item_with(FieldChange {
            values: [("1", "10")].into(),
            ..FieldChange::default()
        });
        assert_eq!(text, ITEM.replace("Item \"a\" 1", "Item \"a\" 10"));
        assert_eq!(places, []);

        // All have another one, which the compiler cannot tell from that of before
        let (text, places) = item_with(FieldChange {
            name: Some("tenths".to_string()),
            values: [("_", "_ * 10")].into(),
            reads: [("_", "_ // 10")].into(),
            ..FieldChange::default()
        });
        let expected = ITEM
            .replace("id : Int", "tenths : Int")
            .replace("Item \"a\" 1", "Item \"a\" (1 * 10)")
            .replace("(other.id + 1)", "((other.tenths // 10 + 1) * 10)")
            .replace("\"e\" other.id", "\"e\" other.tenths")
            .replace(
                "one.id == other.id",
                "one.tenths // 10 == other.tenths // 10",
            )
            .replace("id = item.id + 1", "tenths = (item.tenths // 10 + 1) * 10");
        assert_eq!(text, expected);
        assert_eq!(places, [("Item \"c\"", true), ("Item", true)]);
    }
}
