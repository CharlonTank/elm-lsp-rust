//! One function for all the places that ask the same about the values of a
//! type: whether one is of some variants. It is a case with a branch for each
//! variant, so that the compiler asks about the next one there.

use std::collections::BTreeSet;
use tree_sitter::Node;

use super::declarations::top_level;
use super::variant_operations::{is_comment, type_declaration};
use crate::elm_scan::is_elm_reserved_keyword;
use crate::parser::ElmParser;

/// The code of a function that tells whether a value of a type is one of the
/// variants in `holds`. An `Err` says why there can be none of this name in the
/// module that has this text.
pub fn variant_rule(
    parser: &ElmParser,
    text: &str,
    type_name: &str,
    name: &str,
    holds: &[String],
) -> Result<String, String> {
    if !is_name_of_value(name) {
        return Err(format!("{name} cannot be the name of a function"));
    }
    let tree = parser.parse(text).ok_or("The file cannot be read as Elm")?;
    let declarations = top_level(&tree, text).unwrap_or_default();
    let values = declarations.iter().filter(|it| !it.is_type);
    let values: BTreeSet<&str> = values.map(|it| it.name.as_str()).collect();
    if values.contains(name) {
        return Err(format!(
            "the module of {type_name} has a {name} already. Give another name, or call that one in the code of the answers"
        ));
    }
    let declaration = type_declaration(&tree, text, type_name)
        .ok_or_else(|| format!("the file declares no type {type_name}"))?;
    let variants = variants_of(declaration, text);
    let is_known = |name: &&String| variants.iter().any(|(variant, _)| variant == name);
    if let Some(unknown) = holds.iter().find(|name| !is_known(name)) {
        return Err(format!("{type_name} has no variant {unknown}"));
    }

    let mut cursor = declaration.walk();
    let parameters = declaration
        .children(&mut cursor)
        .filter(|child| child.kind() == "lower_type_name")
        .map(|parameter| format!(" {}", &text[parameter.byte_range()]));
    let applied: String = std::iter::once(type_name.to_string())
        .chain(parameters)
        .collect();
    let argument = argument_for(type_name, name, &values);
    let branches: Vec<String> = variants
        .iter()
        .map(|(variant, arity)| {
            let pattern = format!("{variant}{}", " _".repeat(*arity));
            let is_one = holds.iter().any(|name| name == variant);
            let gives = if is_one { "True" } else { "False" };
            format!("        {pattern} ->\n            {gives}")
        })
        .collect();
    Ok(format!(
        "{name} : {applied} -> Bool\n{name} {argument} =\n    case {argument} of\n{}",
        branches.join("\n\n")
    ))
}

/// The variants of a type, each with how many arguments it takes
fn variants_of<'s>(declaration: Node, text: &'s str) -> Vec<(&'s str, usize)> {
    let mut cursor = declaration.walk();
    let variants = declaration.children_by_field_name("unionVariant", &mut cursor);
    variants
        .filter_map(|variant| {
            let mut cursor = variant.walk();
            let parts = variant.named_children(&mut cursor);
            let parts = parts.filter(|part| !is_comment(*part)).count();
            let name = variant.child_by_field_name("name")?;
            Some((&text[name.byte_range()], parts - 1))
        })
        .collect()
}

fn is_name_of_value(name: &str) -> bool {
    name.starts_with(char::is_lowercase)
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !is_elm_reserved_keyword(name)
}

/// A name for the argument of such a function: the last word of its type, or
/// more of it where the module has a value of that name or Elm keeps it
fn argument_for(type_name: &str, function: &str, values: &BTreeSet<&str>) -> String {
    let words = type_name.char_indices().filter(|(_, c)| c.is_uppercase());
    let from_the_last = words.map(|(at, _)| &type_name[at..]).rev();
    let lowered = from_the_last.map(|words| {
        let mut letters = words.chars();
        let first = letters.next().into_iter().flat_map(char::to_lowercase);
        first.chain(letters).collect::<String>()
    });
    let is_free = |name: &String| {
        name != function && is_name_of_value(name) && !values.contains(name.as_str())
    };
    let others = (1..).map(|number| format!("value{number}"));
    lowered
        .chain(["value".to_string()])
        .chain(others)
        .find(is_free)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(text: &str, name: &str, holds: &[&str]) -> Result<String, String> {
        let holds: Vec<String> = holds.iter().map(|name| name.to_string()).collect();
        variant_rule(&ElmParser::new(), text, "TicketStatus", name, &holds)
    }

    const TYPE: &str = "module Ticket exposing (..)\n\n\ntype TicketStatus\n    = Open\n    | Busy Int (List String) -- with somebody\n    | Closed\n";

    #[test]
    fn a_rule_names_every_variant() {
        assert_eq!(
            rule(TYPE, "isLive", &["Open", "Busy"]).unwrap(),
            "isLive : TicketStatus -> Bool\nisLive status =\n    case status of\n        Open ->\n            True\n\n        Busy _ _ ->\n            True\n\n        Closed ->\n            False"
        );
    }

    #[test]
    fn a_rule_over_a_type_with_parameters_has_them() {
        let text =
            "module T exposing (..)\n\n\ntype TicketStatus a b\n    = Open a\n    | Closed b\n";
        let written = rule(text, "isOpen", &["Open"]).unwrap();
        assert!(
            written.starts_with("isOpen : TicketStatus a b -> Bool\n"),
            "{written}"
        );
    }

    #[test]
    fn its_argument_has_a_name_that_is_free() {
        let argument = |values: &str, name: &str| {
            let written = rule(&format!("{TYPE}\n\n{values}\n"), name, &["Open"]).unwrap();
            let line = written.lines().nth(1).unwrap().to_string();
            line.split(' ').nth(1).unwrap().to_string()
        };
        assert_eq!(argument("other =\n    1", "isOpen"), "status");
        assert_eq!(argument("other =\n    1", "status"), "ticketStatus");
        assert_eq!(argument("status =\n    1", "isOpen"), "ticketStatus");
        let both = "status =\n    1\n\n\nticketStatus =\n    2";
        assert_eq!(argument(both, "isOpen"), "value");
    }

    #[test]
    fn a_rule_that_cannot_be_says_why() {
        let with_one = format!("{TYPE}\n\nisOpen =\n    True\n");
        assert!(rule(&with_one, "isOpen", &["Open"])
            .unwrap_err()
            .contains("has a isOpen already"));
        assert_eq!(
            rule(TYPE, "isOpen", &["Opened"]).unwrap_err(),
            "TicketStatus has no variant Opened"
        );
        for name in ["IsOpen", "is open", "case", ""] {
            assert!(rule(TYPE, name, &["Open"])
                .unwrap_err()
                .contains("cannot be the name of a function"));
        }
    }
}
