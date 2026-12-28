//! The places that pick out variants of a type as values: comparisons, lists,
//! and declarations that name every variant. The compiler accepts them as they
//! are when the type gets another one, and says nothing about it.

use lsp_types::Position;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use tree_sitter::Node;

use super::brackets::{call_of, needs_brackets};
use super::resolve::ModuleUsesOfEach;
use super::variant_operations::{code_before, code_behind, is_comment, uses_in};
use super::{Asks, VariantDecision, VariantPlace};
use crate::parser::{child_of_kind, declaration_of, range_of};

/// An expression that picks out variants, from its first node to its last
struct Place<'t> {
    first: Node<'t>,
    last: Node<'t>,
    is_list: bool,
    /// The variants that it names, by their indices
    named: BTreeSet<usize>,
}

/// Where a module names variants of a type as values
#[derive(Debug, Default)]
pub(super) struct Mentions {
    /// The places that somebody has to look at
    pub decisions: Vec<VariantDecision>,
    /// The declarations with a list that names some of the variants and that
    /// is about something else
    pub passed_over: BTreeSet<String>,
    /// The other declarations that name one to give it as a value
    pub given: BTreeSet<String>,
}

/// The places of a module by where they begin and end, so in their order
#[derive(Default)]
struct Places<'t>(BTreeMap<(usize, usize), Place<'t>>);

impl<'t> Places<'t> {
    fn note(&mut self, first: Node<'t>, last: Node<'t>, is_list: bool, variant: usize) {
        self.0
            .entry((first.start_byte(), last.end_byte()))
            .or_insert_with(|| Place {
                first,
                last,
                is_list,
                named: BTreeSet::new(),
            })
            .named
            .insert(variant);
    }
}

/// What a value of a variant is part of
enum PickedOut<'t> {
    List(Node<'t>),
    /// One side of a comparison
    Side(Node<'t>),
    /// A call that compares, as `List.member Open` does
    Call(Node<'t>),
}

/// Whether a value is the name of a kind. What holds something, as `Busy 3`
/// does, is more a value of its own.
fn is_kind(value: Node) -> bool {
    call_of(value).is_none()
}

/// The values of a module that are variants, by what they are part of
struct Values<'t> {
    /// The places that pick variants out
    places: Places<'t>,
    /// The sides of comparisons that name one, and the calls that look for a
    /// value in a list of nothing but variants
    compared: HashSet<usize>,
    /// The variants alone, without anything that they hold or that holds them
    alone: HashSet<usize>,
    /// The values in none of those places, each with its variant
    others: Vec<(usize, Node<'t>)>,
}

impl<'t> Values<'t> {
    fn of(module: &'t ModuleUsesOfEach) -> Self {
        let source = &*module.source;
        let (names, _) = uses_in(module);
        let values: Vec<(usize, Node)> = names
            .into_iter()
            .filter_map(|(variant, name)| Some((variant, name.parent()?)))
            .collect();
        let lists_of_kinds: HashSet<usize> = values
            .iter()
            .filter(|(_, value)| is_kind(*value))
            .filter_map(|(_, value)| match picked_out_in(*value, source)? {
                PickedOut::List(list) => Some(list.id()),
                _ => None,
            })
            .collect();
        let mut found = Values {
            places: Places::default(),
            compared: HashSet::new(),
            alone: values.iter().map(|(_, value)| value.id()).collect(),
            others: Vec::new(),
        };
        for (variant, value) in values {
            match picked_out_in(value, source) {
                Some(PickedOut::List(list)) if lists_of_kinds.contains(&list.id()) => {
                    match list
                        .parent()
                        .filter(|call| listed_in(*call, source).is_some())
                    {
                        Some(call) => {
                            if items_of(list)
                                .iter()
                                .all(|item| found.alone.contains(&item.id()))
                            {
                                found.compared.insert(call.id());
                            }
                            found.places.note(call, call, false, variant)
                        }
                        None => found.places.note(list, list, true, variant),
                    }
                }
                Some(PickedOut::Call(call)) => found.places.note(call, call, false, variant),
                Some(PickedOut::Side(side)) => {
                    let (first, last) = condition_around(side, source);
                    found.compared.insert(side.id());
                    found.places.note(first, last, false, variant);
                }
                Some(PickedOut::List(_)) | None => found.others.push((variant, value)),
            }
        }
        found
    }
}

/// The lists around these values that have several variants in several items,
/// as a row of tabs has, and whether each one is about the variants
fn lists_of_several(values: &[(usize, Node)], existing: usize) -> HashMap<usize, bool> {
    let mut lists: HashMap<usize, BTreeMap<usize, BTreeSet<usize>>> = HashMap::new();
    for (variant, value) in values.iter().filter(|(_, value)| is_kind(*value)) {
        for (list, item) in lists_around(*value) {
            let items = lists.entry(list.id()).or_default();
            items.entry(item.start_byte()).or_default().insert(*variant);
        }
    }
    let of_several = lists.into_iter().filter_map(|(list, items)| {
        let named: BTreeSet<&usize> = items.values().flatten().collect();
        if items.len() < 2 || named.len() < 2 {
            return None;
        }
        // A list of all kinds has one item for each. One that names a kind again and again, or few
        // of many kinds, is about something else.
        let once = items.values().map(BTreeSet::len).sum::<usize>() == named.len();
        Some((list, once && named.len() * 2 >= existing))
    });
    of_several.collect()
}

/// The places of a module that somebody has to look at when a type of the
/// module `home` gets the last one of these variants. Where the type is one
/// `of_messages`, naming one to send it says nothing about the others.
pub(super) fn mentions_in(
    module: &ModuleUsesOfEach,
    home: &str,
    variants: &[String],
    of_messages: bool,
) -> Mentions {
    let Some((fresh, existing)) = variants.split_last() else {
        return Mentions::default();
    };
    let source = &*module.source;
    let Values {
        mut places,
        compared,
        alone,
        mut others,
    } = Values::of(module);
    if of_messages {
        others.clear();
    }

    let lists = lists_of_several(&others, existing.len());
    let mut passed_over: BTreeSet<String> = BTreeSet::new();
    // The variants that a declaration names in none of these places, and where
    let mut left: BTreeMap<usize, (Node, BTreeSet<usize>, Vec<Position>)> = BTreeMap::new();
    for (variant, value) in others {
        let mut around = lists_around(value).map(|(list, _)| list);
        let innermost = around.find(|list| {
            let is_about_them = lists.get(&list.id());
            if is_about_them == Some(&false) {
                passed_over.insert(name_of_declaration(*list, source));
            }
            is_about_them == Some(&true)
        });
        if let Some(list) = innermost {
            places.note(list, list, true, variant);
            continue;
        }
        let top = declaration_of(value);
        let named = left.entry(top.start_byte());
        let (_, variants, names) = named.or_insert_with(|| (top, BTreeSet::new(), Vec::new()));
        variants.insert(variant);
        names.push(range_of(value).start);
    }

    let decision = |node: Node, place: VariantPlace| VariantDecision {
        uri: module.uri.clone(),
        declaration: name_of_declaration(node, source),
        at: range_of(node).start,
        place,
    };
    let qualifier = module.qualifier_for(home);
    let picked = places.0.into_values().map(|place| {
        let condition = nodes_between(place.first, place.last);
        let looks_in = match condition[..] {
            [call] => listed_in(call, source),
            _ => None,
        };
        let with_it = match (place.is_list, looks_in) {
            (true, _) => list_with(place.first, &alone, source, fresh),
            (false, Some((_, list))) => {
                list_with(list, &alone, source, fresh).map(|list_with_it| {
                    let before = &source[place.first.start_byte()..list.start_byte()];
                    format!("{before}{list_with_it}")
                })
            }
            (false, None) => condition_with(&condition, &alone, source, fresh),
        };
        let asked = asked_in(&condition, &alone, source).filter(|_| !place.is_list);
        let named = place.named.iter().map(|index| existing[*index].clone());
        let names = VariantPlace::Names {
            end: range_of(place.last).end,
            variants: named.collect(),
            is_list: place.is_list,
            gives: outcome(&condition, &compared, source),
            with_it,
            asks: asked.and_then(|asked| asked.of(existing, qualifier.as_ref()?)),
        };
        decision(place.first, names)
    });
    let names_most = |named: &BTreeSet<usize>| named.len() * 4 >= existing.len() * 3;
    let (naming_all, naming_few): (Vec<_>, Vec<_>) = left
        .into_values()
        .partition(|(_, named, _)| existing.len() > 1 && names_most(named));
    let given = naming_few
        .iter()
        .map(|(top, ..)| name_of_declaration(*top, source))
        .filter(|name| !passed_over.contains(name))
        .collect();
    let naming_all = naming_all.into_iter().map(|(top, named, names)| {
        let but = existing.iter().enumerate();
        let but = but.filter(|(index, _)| !named.contains(index));
        let but = but.map(|(_, name)| name.clone()).collect();
        decision(top, VariantPlace::NamesAll { but, names })
    });
    Mentions {
        decisions: picked.chain(naming_all).collect(),
        passed_over,
        given,
    }
}

/// What a condition gives for the new variant, if that hangs on nothing else.
/// None of the sides in `compared` names it, so it equals none of them.
fn outcome(condition: &[Node], compared: &HashSet<usize>, source: &str) -> Option<bool> {
    let text = |node: &Node| &source[node.byte_range()];
    for (operator, decides) in [("||", true), ("&&", false)] {
        if !condition.iter().any(|node| text(node) == operator) {
            continue;
        }
        let parts: Vec<Option<bool>> = condition
            .split(|node| text(node) == operator)
            .map(|part| outcome(part, compared, source))
            .collect();
        if parts.contains(&Some(decides)) {
            return Some(decides);
        }
        return (!parts.contains(&None)).then_some(!decides);
    }
    match condition {
        [left, operator, right] if [left, right].iter().any(|it| compared.contains(&it.id())) => {
            Some(text(operator) == "/=")
        }
        [call] if compared.contains(&call.id()) => Some(false),
        [one] if one.kind() == "parenthesized_expr" => {
            outcome(&nodes_in_brackets(*one), compared, source)
        }
        [one] if one.kind() == "function_call_expr" => {
            let called = one.child_by_field_name("target")?;
            let given = items_of(*one).pop()?;
            (text(&called) == "not")
                .then(|| outcome(&[given], compared, source))?
                .map(|given| !given)
        }
        _ => None,
    }
}

/// The nodes of a list or a call that are code
fn items_of(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    let items = node.named_children(&mut cursor);
    items.filter(|item| !item.is_extra()).collect()
}

/// The value and the list of a call that looks for the one in the other
fn listed_in<'t>(call: Node<'t>, source: &str) -> Option<(Node<'t>, Node<'t>)> {
    let is_call = call.kind() == "function_call_expr";
    match *(if is_call { items_of(call) } else { Vec::new() }) {
        [called, value, list] => (&source[called.byte_range()] == "List.member"
            && list.kind() == "list_expr")
            .then_some((value, list)),
        _ => None,
    }
}

/// A list of nothing but variants with one more at its end
fn list_with(list: Node, alone: &HashSet<usize>, source: &str, fresh: &str) -> Option<String> {
    let items = items_of(list);
    let last = items.last()?;
    items
        .iter()
        .all(|item| alone.contains(&item.id()))
        .then(|| {
            let beside = beside(&source[last.byte_range()], fresh);
            let (before, behind) = (
                &source[list.start_byte()..last.end_byte()],
                &source[last.end_byte()..list.end_byte()],
            );
            format!("{before}, {beside}{behind}")
        })
}

/// The new variant as a name of another one is written, with the module before it
fn beside(name: &str, fresh: &str) -> String {
    match name.rsplit_once('.') {
        Some((module, _)) => format!("{module}.{fresh}"),
        None => fresh.to_string(),
    }
}

/// A comparison of a value with a variant, in a condition
struct Comparison<'t, 's> {
    /// The indices of its nodes in the condition
    nodes: Range<usize>,
    /// The first of them, and the last: one where it has brackets around it
    first: Node<'t>,
    last: Node<'t>,
    value: &'s str,
    operator: &'s str,
    variant: &'s str,
}

impl<'t, 's> Comparison<'t, 's> {
    /// The comparisons in a condition, with those that have brackets around them
    fn all_in(condition: &[Node<'t>], alone: &HashSet<usize>, source: &'s str) -> Vec<Self> {
        let text = |node: Node| &source[node.byte_range()];
        let read = |of: &[Node], nodes: Range<usize>| {
            let [left, operator, right] = *of else {
                return None;
            };
            let (value, variant) = match (alone.contains(&left.id()), alone.contains(&right.id())) {
                (false, true) => (left, right),
                (true, false) => (right, left),
                _ => return None,
            };
            let compares = matches!(text(operator), "==" | "/=");
            compares.then(|| Comparison {
                first: condition[nodes.start],
                last: condition[nodes.end - 1],
                nodes,
                value: text(value),
                operator: text(operator),
                variant: text(variant),
            })
        };
        let found = condition.iter().enumerate().filter_map(|(at, node)| {
            let here = condition.get(at..at + 3);
            here.and_then(|nodes| read(nodes, at..at + 3))
                .or_else(|| read(&nodes_in_brackets(*node), at..at + 1))
        });
        found.collect()
    }
}

/// The comparisons of a condition where they ask one thing: whether a value is
/// one of some variants, or whether it is none of them
struct OneQuestion<'t, 's> {
    comparisons: Vec<Comparison<'t, 's>>,
    joined_by: &'static str,
}

impl<'t, 's> OneQuestion<'t, 's> {
    fn of(condition: &[Node<'t>], alone: &HashSet<usize>, source: &'s str) -> Option<Self> {
        let text = |node: &Node| &source[node.byte_range()];
        let comparisons = Comparison::all_in(condition, alone, source);
        let (first, last) = (comparisons.first()?, comparisons.last()?);
        let joined_by = if first.operator == "==" { "||" } else { "&&" };
        let joins = |node: &Node| matches!(text(node), "||" | "&&");
        let is_one = comparisons
            .iter()
            .all(|it| it.value == first.value && it.operator == first.operator)
            && condition[first.nodes.start..last.nodes.start]
                .iter()
                .all(|node| !joins(node) || text(node) == joined_by);
        is_one.then_some(Self {
            comparisons,
            joined_by,
        })
    }
}

/// A condition that asks whether a value is one of some variants, or none of
/// them, with the new one among those
fn condition_with(
    condition: &[Node],
    alone: &HashSet<usize>,
    source: &str,
    fresh: &str,
) -> Option<String> {
    let OneQuestion {
        comparisons,
        joined_by,
    } = OneQuestion::of(condition, alone, source)?;
    let (first, last) = (comparisons.first()?, comparisons.last()?);
    let before = &source[condition.first()?.start_byte()..first.first.start_byte()];
    let these = &source[first.first.start_byte()..last.last.end_byte()];
    let behind = &source[last.last.end_byte()..condition.last()?.end_byte()];
    let another = format!(
        "{} {} {}",
        first.value,
        first.operator,
        beside(last.variant, fresh)
    );
    let these = format!("{these} {joined_by} {another}");
    // `&&` binds more than `||`, so a comparison beside it needs brackets with another one
    match needs_brackets(first.first, last.last, source, &these) {
        false => Some(format!("{before}{these}{behind}")),
        true if comparisons.len() == 1 => Some(format!("{before}({these}){behind}")),
        true => None,
    }
}

/// Code that does nothing but ask whether a value is one of some variants
struct Asked<'t, 's> {
    first: Node<'t>,
    last: Node<'t>,
    value: &'s str,
    /// The variants as they are written there
    named: Vec<&'s str>,
    /// Whether it asks for all but those
    is_none_of: bool,
}

impl Asked<'_, '_> {
    /// The same by the names of the variants that the type had
    fn of(self, existing: &[String], qualifier: &str) -> Option<Asks> {
        // Its lines have a place of their own that they cannot keep in a call
        if self.value.contains('\n') {
            return None;
        }
        let bare = |name: &str| name.rsplit('.').next().map(str::to_string);
        let named: BTreeSet<String> = self.named.into_iter().filter_map(bare).collect();
        let (named, others): (Vec<String>, Vec<String>) =
            existing.iter().cloned().partition(|it| named.contains(it));
        let (of, not_of) = match self.is_none_of {
            true => (others, named),
            false => (named, others),
        };
        Some(Asks {
            start: range_of(self.first).start,
            end: range_of(self.last).end,
            value: self.value.to_string(),
            of,
            not_of,
            qualifier: qualifier.to_string(),
        })
    }
}

/// The part of a condition that does nothing but ask whether a value is one of
/// some variants, so that a function of the value can stand in its place
fn asked_in<'t, 's>(
    condition: &[Node<'t>],
    alone: &HashSet<usize>,
    source: &'s str,
) -> Option<Asked<'t, 's>> {
    let text = |node: &Node| &source[node.byte_range()];
    if let [call] = condition {
        if let Some((value, list)) = listed_in(*call, source) {
            let items = items_of(list);
            let are_variants = items.iter().all(|item| alone.contains(&item.id()));
            return are_variants.then(|| Asked {
                first: *call,
                last: *call,
                value: text(&value),
                named: items.iter().map(text).collect(),
                is_none_of: false,
            });
        }
    }
    let OneQuestion {
        comparisons,
        joined_by,
    } = OneQuestion::of(condition, alone, source)?;
    let (first, last) = (comparisons.first()?, comparisons.last()?);
    // Something else can stand between them, or take one of them to itself, as in `a && s == X || s == Y`
    let are_together = comparisons
        .windows(2)
        .all(|two| two[0].nodes.end + 1 == two[1].nodes.start);
    let before = first.nodes.start.checked_sub(1);
    let around = [before, Some(last.nodes.end)].into_iter().flatten();
    let is_torn = joined_by == "||"
        && comparisons.len() > 1
        && around
            .filter_map(|at| condition.get(at))
            .any(|node| text(node) == "&&");
    (are_together && !is_torn).then(|| Asked {
        first: first.first,
        last: last.last,
        value: first.value,
        named: comparisons.iter().map(|it| it.variant).collect(),
        is_none_of: first.operator == "/=",
    })
}

/// The nodes of the operation that a node has in brackets, or what else it has there
fn nodes_in_brackets(node: Node) -> Vec<Node> {
    if node.kind() != "parenthesized_expr" {
        return Vec::new();
    }
    let Some(inner) = node.named_child(0) else {
        return Vec::new();
    };
    let ends = match inner.kind() {
        "bin_op_expr" => inner
            .child(0)
            .zip(inner.child(inner.child_count().saturating_sub(1))),
        _ => None,
    };
    let (first, last) = ends.unwrap_or((inner, inner));
    nodes_between(first, last)
}

/// The nodes from one to another beside it
fn nodes_between<'t>(first: Node<'t>, last: Node<'t>) -> Vec<Node<'t>> {
    let mut nodes: Vec<Node> = std::iter::successors(Some(first), |node| {
        node.next_sibling().filter(|_| node.id() != last.id())
    })
    .collect();
    nodes.retain(|node| !is_comment(*node));
    nodes
}

/// The name of the top-level declaration that a node is in
pub(super) fn name_of_declaration(node: Node, source: &str) -> String {
    child_of_kind(declaration_of(node), "function_declaration_left")
        .and_then(|left| left.child(0))
        .map_or(String::new(), |name| source[name.byte_range()].to_string())
}

/// The comparison or the list in which a value is one of the things that are
/// compared or listed. The value can stand there in brackets, in a tuple or in
/// a constructor, as `Open` does in `( Open, "open" )` and `Just Open`.
fn picked_out_in<'t>(value: Node<'t>, source: &str) -> Option<PickedOut<'t>> {
    let text = |node: Node| &source[node.byte_range()];
    let mut operand = value;
    loop {
        let parent = operand.parent()?;
        match parent.kind() {
            "parenthesized_expr" | "tuple_expr" => {}
            "list_expr" => return Some(PickedOut::List(parent)),
            "bin_op_expr" => {
                let compares = |side: Option<Node>| {
                    side.is_some_and(|operator| matches!(text(operator), "==" | "/="))
                };
                return (compares(code_before(operand)) || compares(code_behind(operand)))
                    .then_some(PickedOut::Side(operand));
            }
            "function_call_expr" => {
                let target = parent.child_by_field_name("target")?;
                let called = text(target).rsplit('.').next().unwrap_or("");
                if matches!(called, "(==)" | "(/=)" | "member") {
                    return Some(PickedOut::Call(parent));
                }
                if target.id() != operand.id() && !called.starts_with(char::is_uppercase) {
                    return None;
                }
            }
            _ => return None,
        }
        operand = parent;
    }
}

/// The condition that an operand of a comparison belongs to: all of `a == X ||
/// b`, up to a pipe, which takes the condition as a whole. Brackets around a
/// comparison alone change nothing, as in `(a == X) || b`.
fn condition_around<'t>(operand: Node<'t>, source: &str) -> (Node<'t>, Node<'t>) {
    let binds = |operator: &Node| !matches!(&source[operator.byte_range()], "|>" | "<|");
    let (mut first, mut last) = (operand, operand);
    while let Some(before) = code_before(first).filter(binds).and_then(code_before) {
        first = before;
    }
    while let Some(behind) = code_behind(last).filter(binds).and_then(code_behind) {
        last = behind;
    }
    let is_alone = nodes_between(first, last).len() == 3;
    let in_brackets = first
        .parent()
        .and_then(|operation| operation.parent())
        .filter(|brackets| is_alone && brackets.kind() == "parenthesized_expr")
        .filter(|brackets| {
            let is_operand = |parent: Node| parent.kind() == "bin_op_expr";
            brackets.parent().is_some_and(is_operand)
        });
    match in_brackets {
        Some(brackets) => condition_around(brackets, source),
        None => (first, last),
    }
}

/// The lists that a node stands in, from the innermost out, each with the item
/// of it that holds the node
fn lists_around(node: Node) -> impl Iterator<Item = (Node, Node)> {
    let steps = std::iter::successors(Some(node), |below| below.parent());
    steps
        .clone()
        .skip(1)
        .zip(steps)
        .filter(|(list, _)| list.kind() == "list_expr")
}

#[cfg(test)]
mod tests {
    use super::super::test_support::project;
    use super::super::{AddedVariant, VariantPlace};
    use lsp_types::Position;
    use std::fs;

    /// The places that ask for a look when `Status` gets another variant, as
    /// the text of each place with the variants that it names
    fn mentions(code: &str) -> Vec<String> {
        let (dir, mut workspace) = project(&[]);
        let file = dir.path().join("src/Status.elm");
        let text = format!(
            "module Status exposing (..)\n\n\ntype Status\n    = Open\n    | Busy Int\n    | Closed\n\n\n{code}\n"
        );
        fs::write(&file, &text).unwrap();
        workspace.initialize().unwrap();
        let uri = lsp_types::Url::from_file_path(&file).unwrap();
        let added = workspace
            .add_variant(&uri, "Status", "OnHold", None, None, false)
            .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        added
            .decisions
            .iter()
            .map(|decision| match &decision.place {
                VariantPlace::Names {
                    end,
                    variants,
                    is_list,
                    gives,
                    ..
                } => {
                    assert_eq!(decision.at.line, end.line);
                    let line = lines[end.line as usize];
                    let place = &line[decision.at.character as usize..end.character as usize];
                    let kind = if *is_list { "lists" } else { "compares" };
                    let gives = gives.map_or(String::new(), |gives| format!(": {gives}"));
                    format!("{place} {kind} {}{gives}", variants.join(" "))
                }
                VariantPlace::NamesAll { but, .. } => {
                    format!("{} names all but [{}]", decision.declaration, but.join(" "))
                }
                VariantPlace::TakenBy {
                    patterns, partly, ..
                } => {
                    let taken = if *partly { "some of it" } else { "it" };
                    format!("{} takes {taken}", patterns.join(" and "))
                }
            })
            .collect()
    }

    #[test]
    fn a_condition_that_compares_with_variants_is_one_place() {
        assert_eq!(
            mentions("isLive s n =\n    s == Open || n > 1 && s /= Closed"),
            ["s == Open || n > 1 && s /= Closed compares Open Closed"]
        );
        assert_eq!(
            mentions("f s =\n    s |> g |> not <| Just s == Just Open"),
            ["Just s == Just Open compares Open: false"]
        );
        assert_eq!(
            mentions("f s =\n    ( s, 1 ) == ( Busy 2, 1 )"),
            ["( s, 1 ) == ( Busy 2, 1 ) compares Busy: false"]
        );
        assert_eq!(
            mentions("f list =\n    List.any ((==) Closed) list && List.member Open list"),
            [
                "(==) Closed compares Closed",
                "List.member Open list compares Open"
            ]
        );
        assert!(mentions("f s =\n    g Open == s").is_empty());
    }

    #[test]
    fn a_condition_tells_what_it_gives_for_the_new_variant() {
        let gives = |condition: &str| {
            let [place] = &mentions(&format!("f s n =\n    {condition}"))[..] else {
                panic!("{condition} is not one place");
            };
            place.rsplit_once(": ").map(|(_, gives)| gives == "true")
        };
        assert_eq!(gives("s == Open || s == Closed"), Some(false));
        assert_eq!(gives("s /= Open && Closed /= s"), Some(true));
        assert_eq!(gives("s == Open || n > 1"), None);
        assert_eq!(gives("s == Open && n > 1"), Some(false));
        assert_eq!(gives("s /= Open || n > 1"), Some(true));
        assert_eq!(gives("n > 1 && s /= Open"), None);
        assert_eq!(gives("not (n > 1) && s == Open"), Some(false));

        // Each condition in brackets is a place too
        assert_eq!(
            mentions("f s =\n    s == Open || not (s == Closed)"),
            [
                "s == Open || not (s == Closed) compares Open: true",
                "s == Closed compares Closed: false"
            ]
        );
        assert_eq!(
            mentions("f s =\n    (s == Open) || (s == Closed)"),
            ["(s == Open) || (s == Closed) compares Open Closed: false"]
        );
    }

    /// The places of some code as they are with the new variant beside the others, each
    /// empty where that is not known
    fn all_with_it(code: &str) -> Vec<String> {
        let (dir, mut workspace) = project(&[]);
        let file = dir.path().join("src/Status.elm");
        let status =
            "module Status exposing (..)\n\n\ntype Status\n    = Open\n    | Busy\n    | Closed\n";
        fs::write(&file, status).unwrap();
        let user =
            format!("module User exposing (..)\n\nimport Status as S\n\n\nf s n =\n    {code}\n");
        fs::write(dir.path().join("src/User.elm"), user).unwrap();
        workspace.initialize().unwrap();
        let uri = lsp_types::Url::from_file_path(&file).unwrap();
        let added = workspace
            .add_variant(&uri, "Status", "OnHold", None, None, false)
            .unwrap();
        let places = added.decisions.iter().map(|decision| &decision.place);
        let with_it = places.map(|place| match place {
            VariantPlace::Names { with_it, .. } => with_it.clone().unwrap_or_default(),
            other => panic!("{other:?}"),
        });
        with_it.collect()
    }

    #[test]
    fn a_place_takes_the_new_variant_beside_the_others() {
        let with_it = |code: &str| match &all_with_it(code)[..] {
            [one] => one.clone(),
            places => panic!("{code} is not one place: {places:?}"),
        };
        assert_eq!(
            with_it("[ S.Open, S.Busy ]"),
            "[ S.Open, S.Busy, S.OnHold ]"
        );
        assert_eq!(with_it("[ tab S.Open, tab S.Busy ]"), "");
        assert_eq!(
            with_it("s == S.Open || n > 1 || S.Busy == s"),
            "s == S.Open || n > 1 || S.Busy == s || s == S.OnHold"
        );
        assert_eq!(
            with_it("(s == S.Open) || (s == S.Busy) || n > 1"),
            "(s == S.Open) || (s == S.Busy) || s == S.OnHold || n > 1"
        );
        assert_eq!(
            with_it("n > 1 || s /= S.Open && s /= S.Busy"),
            "n > 1 || s /= S.Open && s /= S.Busy && s /= S.OnHold"
        );
        assert_eq!(
            with_it("n > 1 && s == S.Open"),
            "n > 1 && (s == S.Open || s == S.OnHold)"
        );
        assert_eq!(
            with_it("(s == S.Open) == n || n"),
            "((s == S.Open) || s == S.OnHold) == n || n"
        );
        // Comments are passed over
        assert_eq!(
            with_it("n > 1 -- big\n        || s == {- first -} S.Open"),
            "n > 1 -- big\n        || s == {- first -} S.Open || s == S.OnHold"
        );
        assert_eq!(with_it("n > 1 && s == S.Open || s == S.Busy"), "");
        assert_eq!(with_it("s == S.Open || n == S.Busy"), "");
        assert_eq!(with_it("s == S.Open || s /= S.Busy"), "");
        assert_eq!(with_it("Just s == Just S.Open"), "");
        assert_eq!(
            with_it("List.member s [ S.Open, S.Busy ]"),
            "List.member s [ S.Open, S.Busy, S.OnHold ]"
        );
    }

    #[test]
    fn what_stands_beside_a_list_that_is_looked_in_stays_there() {
        assert_eq!(
            all_with_it("List.member s [ S.Open ] || S.Busy /= s"),
            [
                "List.member s [ S.Open, S.OnHold ]",
                "List.member s [ S.Open ] || S.Busy /= s && s /= S.OnHold"
            ]
        );
        assert_eq!(
            all_with_it("List.member s [ S.Open ] && n > 1 || s == S.Busy"),
            [
                "List.member s [ S.Open, S.OnHold ]",
                "List.member s [ S.Open ] && n > 1 || s == S.Busy || s == S.OnHold"
            ]
        );
    }

    /// What a function of a value can stand in for in a condition, with the
    /// value and what it is true for
    fn asked(condition: &str) -> Option<String> {
        let (dir, mut workspace) = project(&[]);
        let file = dir.path().join("src/Status.elm");
        fs::write(
            &file,
            "module Status exposing (..)\n\n\ntype Status\n    = Open\n    | Busy\n    | Closed\n",
        )
        .unwrap();
        let text = format!(
            "module Page exposing (..)\n\nimport Status as S exposing (Status(..))\n\n\nf s n a =\n    {condition}\n"
        );
        fs::write(dir.path().join("src/Page.elm"), &text).unwrap();
        workspace.initialize().unwrap();
        let uri = lsp_types::Url::from_file_path(&file).unwrap();
        let added = workspace
            .add_variant(&uri, "Status", "OnHold", None, None, false)
            .unwrap();
        let line = text.lines().last().unwrap();
        let asked = added
            .decisions
            .iter()
            .find_map(|decision| match &decision.place {
                VariantPlace::Names { asks, .. } => asks.as_ref(),
                _ => None,
            })?;
        assert_eq!(asked.qualifier, "S.");
        let code = &line[asked.start.character as usize..asked.end.character as usize];
        let (value, of) = (&asked.value, asked.of.join(" "));
        Some(format!("{code}: {value} {of}/{}", asked.not_of.join(" ")))
    }

    #[test]
    fn a_condition_can_ask_for_nothing_but_variants_of_a_value() {
        let is = |condition: &str, expected: &str| {
            assert_eq!(asked(condition).as_deref(), Some(expected), "{condition}")
        };
        is(
            "s == Open || s == Busy",
            "s == Open || s == Busy: s Open Busy/Closed",
        );
        is(
            "s /= S.Open && s /= S.Busy",
            "s /= S.Open && s /= S.Busy: s Closed/Open Busy",
        );
        is("Closed == g s", "Closed == g s: g s Closed/Open Busy");
        // Beside other questions
        is("n > 1 && s == Open", "s == Open: s Open/Busy Closed");
        is(
            "n > 1 || s == Open || s == Busy || a",
            "s == Open || s == Busy: s Open Busy/Closed",
        );
        is(
            "n > 1 || s /= Open && s /= Busy",
            "s /= Open && s /= Busy: s Closed/Open Busy",
        );
        is(
            "a && (s == Open || s == Busy)",
            "s == Open || s == Busy: s Open Busy/Closed",
        );
        is(
            "(s == Open) || (s == Busy)",
            "(s == Open) || (s == Busy): s Open Busy/Closed",
        );
        is(
            "not (List.member s.now [ Open, Busy ])",
            "List.member s.now [ Open, Busy ]: s.now Open Busy/Closed",
        );
    }

    #[test]
    fn a_condition_that_asks_for_more_is_no_place_for_a_function() {
        for condition in [
            "s == Open || a == Busy",
            "s == Open || n > 1 || s == Busy",
            "a && s == Open || s == Busy",
            "s == Open || s == Busy && a",
            "s == Open || s /= Busy",
            "Just s == Just Open",
            "List.member s [ Open, a ]",
            "List.member Open s",
            "[ Open, Busy ]",
        ] {
            assert_eq!(asked(condition), None, "{condition}");
        }
    }

    #[test]
    fn the_places_of_a_declaration_stay_together() {
        assert_eq!(
            mentions("a s =\n    s == Closed\n\n\nb s =\n    ( s == Open, [ Open, Closed ] )"),
            [
                "s == Open compares Open: false",
                "[ Open, Closed ] lists Open Closed",
                "s == Closed compares Closed: false"
            ]
        );
    }

    #[test]
    fn a_list_of_variants_is_a_place() {
        assert_eq!(
            mentions("some =\n    [ Open, Busy 1 ]"),
            ["[ Open, Busy 1 ] lists Open Busy"]
        );
        assert_eq!(
            mentions("names =\n    [ ( \"open\", Open ), ( \"closed\", Closed ) ]"),
            ["[ ( \"open\", Open ), ( \"closed\", Closed ) ] lists Open Closed"]
        );
        // Items that are built from a variant each, in the innermost list that has several
        assert_eq!(
            mentions("tabs =\n    [ [ tab 1 [ to Open ], tab 2 [ to Closed ] ], [ x ] ]"),
            ["[ tab 1 [ to Open ], tab 2 [ to Closed ] ] lists Open Closed"]
        );
        assert!(mentions("one =\n    [ tab Open, tab x ]").is_empty());
    }

    /// A type of this name with the variants `A` to `E` and some code beside
    /// it, once `F` is added
    fn with_f(type_name: &str, code: &str) -> AddedVariant {
        let (dir, mut workspace) = project(&[]);
        let file = dir.path().join("src/Kind.elm");
        let text = format!("module Kind exposing (..)\n\n\ntype {type_name}\n    = A\n    | B Int\n    | C\n    | D\n    | E\n\n\n{code}\n");
        fs::write(&file, text).unwrap();
        workspace.initialize().unwrap();
        let uri = lsp_types::Url::from_file_path(&file).unwrap();
        workspace
            .add_variant(&uri, type_name, "F", None, None, false)
            .unwrap()
    }

    #[test]
    fn declarations_that_only_give_a_variant_are_named() {
        let given = |type_name: &str, code: &str| -> Vec<String> {
            let added = with_f(type_name, code);
            added.given.into_values().flatten().collect()
        };
        let code = "start =\n    { kind = A }\n\n\nnext n =\n    if n > 1 then\n        B n\n\n    else\n        C\n\n\nisA kind =\n    kind == A\n\n\nrow =\n    [ button A, button C ]\n\n\nread kind =\n    case kind of\n        A ->\n            1\n\n        _ ->\n            2";
        assert_eq!(given("Kind", code), ["next", "start"]);
        assert_eq!(given("ViewMsg", code), Vec::<String>::new());
    }

    #[test]
    fn a_list_about_something_else_is_passed_over() {
        let passed_over = |type_name: &str, code: &str| {
            let added = with_f(type_name, code);
            let names = added.passed_over.into_values().flatten().collect();
            (added.decisions.len(), names)
        };
        let none: Vec<String> = Vec::new();
        assert_eq!(
            passed_over("Kind", "tabs =\n    [ tab A, tab (B 1), tab C, tab D ]"),
            (1, none.clone())
        );
        // One item of many kinds, and a kind that comes again
        let few = "row =\n    [ button A, button C ]";
        assert_eq!(passed_over("Kind", few), (0, vec!["row".to_string()]));
        let again = "rows =\n    [ go A, go C, go D, back A ]";
        assert_eq!(passed_over("Kind", again), (0, vec!["rows".to_string()]));
        // Values that hold something are data, and some kinds alone are a choice among them
        assert_eq!(
            passed_over("Kind", "some =\n    [ B 1, B 2 ]"),
            (0, none.clone())
        );
        assert_eq!(
            passed_over("Kind", "some =\n    [ A, C ]"),
            (1, none.clone())
        );
        // A view names the messages that it sends
        let view = "view =\n    [ button A, button C, button D, button E ]";
        assert_eq!(passed_over("Kind", view), (1, none.clone()));
        assert_eq!(passed_over("ViewMsg", view), (0, none));
    }

    #[test]
    fn every_branch_that_takes_the_new_variant_is_named() {
        assert_eq!(
            mentions("f s n =\n    case ( s, n ) of\n        ( Open, 1 ) ->\n            1\n\n        ( _, 2 ) ->\n            2\n\n        ( Closed, _ ) ->\n            3\n\n        _ ->\n            4"),
            ["( _, 2 ) and _ takes it"]
        );
        // Beside the branch that the case gets for the rest
        assert_eq!(
            mentions("f s m =\n    case ( s, m ) of\n        ( _, Nothing ) ->\n            0\n\n        ( Open, Just _ ) ->\n            1\n\n        ( Busy _, Just _ ) ->\n            2\n\n        ( Closed, Just _ ) ->\n            3"),
            ["( _, Nothing ) takes some of it"]
        );
    }

    #[test]
    fn a_declaration_that_names_every_variant_is_a_place() {
        let read = "read text =\n    case text of\n        \"open\" ->\n            Just Open\n\n        \"closed\" ->\n            Just Closed\n\n        _ ->\n            ";
        assert_eq!(
            mentions(&format!("{read}Just (Busy 1)")),
            ["read names all but []"]
        );
        assert!(mentions(&format!("{read}Nothing")).is_empty());
        // One that leaves out a few of many
        let (dir, mut workspace) = project(&[]);
        let file = dir.path().join("src/Kind.elm");
        fs::write(&file, "module Kind exposing (..)\n\n\ntype Kind\n    = A\n    | B\n    | C\n    | D\n\n\nread text =\n    if text == \"a\" then\n        A\n\n    else if text == \"b\" then\n        B\n\n    else\n        D\n").unwrap();
        workspace.initialize().unwrap();
        let uri = lsp_types::Url::from_file_path(&file).unwrap();
        let added = workspace
            .add_variant(&uri, "Kind", "E", None, None, false)
            .unwrap();
        let but = vec!["C".to_string()];
        let names = [(12, 8), (15, 8), (18, 8)].map(|(line, at)| Position::new(line, at));
        let names = Vec::from(names);
        assert_eq!(
            added.decisions[0].place,
            VariantPlace::NamesAll { but, names }
        );
    }

    #[test]
    fn places_with_several_variants_come_before_branches_and_those_with_one() {
        assert_eq!(
            mentions(
                "a s =\n    s == Open\n\n\nb s =\n    case s of\n        Open ->\n            1\n\n        _ ->\n            2\n\n\nc =\n    [ Open, Closed ]"
            ),
            [
                "[ Open, Closed ] lists Open Closed",
                "_ takes it",
                "s == Open compares Open: false"
            ]
        );
    }
}
