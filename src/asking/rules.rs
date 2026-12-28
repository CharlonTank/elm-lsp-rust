//! One function for the questions that ask the same of a value: whether it is of some
//! variants

use super::draft::{AsksFor, Question};
use crate::groups::grouped;
use crate::text::code::{in_brackets, is_one_piece};

/// For how many questions such a function is worth its name
const LEAST_ALIKE: usize = 3;

/// What stands in the place of code that asks for variants once there is a function `rule`
/// for those in `holds`: a call, or its opposite. `None` for code that asks for others.
pub(super) fn call_of(asks: &AsksFor, rule: &str, holds: &[String]) -> Option<String> {
    let is_in = |name: &String| holds.contains(name);
    let value = match is_one_piece(&asks.value) {
        true => asks.value.clone(),
        false => in_brackets(&asks.value),
    };
    let call = format!("{}{rule} {value}", asks.qualifier);
    if asks.of.iter().all(is_in) && !asks.not_of.iter().any(is_in) {
        return Some(call);
    }
    let is_opposite = asks.not_of.iter().all(is_in) && !asks.of.iter().any(is_in);
    is_opposite.then(|| format!("not ({call})"))
}

/// The variants that an answer names, without the modules in front of them
pub(super) fn names_in(given: &[String]) -> Vec<String> {
    let names = given.iter().map(|name| {
        let name = name.trim();
        name.rsplit('.').next().unwrap_or(name).to_string()
    });
    names.collect()
}

/// The most questions that one function could answer, or none where those are too few. They
/// part the variants of a type in the same two, and one of them names several: a rule is
/// seldom about one variant.
pub(super) fn alike<'q>(questions: &[&'q Question]) -> Vec<(usize, &'q AsksFor)> {
    let asking = questions.iter().filter_map(|question| {
        let asks = question.asks()?;
        let is_parting = !asks.of.is_empty() && !asks.not_of.is_empty();
        is_parting.then_some((question.number, asks))
    });
    let parted = grouped(asking.map(|(number, asks)| {
        let mut parts = [&asks.of, &asks.not_of];
        parts.sort();
        ((&asks.home, &asks.type_name, parts), (number, asks))
    }));
    let groups = parted.into_iter().map(|(_, group)| group);
    let is_worth_it = |group: &Vec<(usize, &AsksFor)>| {
        group.len() >= LEAST_ALIKE && group.iter().any(|(_, asks)| asks.is_of_several)
    };
    // The first of those with the most
    let largest = groups.rev().filter(is_worth_it).max_by_key(Vec::len);
    largest.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn asks(value: &str, of: &[&str], not_of: &[&str]) -> AsksFor {
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        AsksFor {
            place: 0..0,
            home: PathBuf::from("/p/src/Ticket.elm"),
            type_name: "Status".to_string(),
            value: value.to_string(),
            of: names(of),
            not_of: names(not_of),
            qualifier: "Ticket.".to_string(),
            is_of_several: of.len() > 1,
        }
    }

    #[test]
    fn a_function_stands_for_what_it_says_and_for_the_opposite() {
        let holds = names_in(&["Ticket.Open".to_string(), " Busy ".to_string()]);
        assert_eq!(holds, ["Open", "Busy"]);
        let call = |value: &str, of: &[&str], not_of: &[&str]| {
            call_of(&asks(value, of, not_of), "isLive", &holds)
        };
        assert_eq!(
            call("row.status", &["Open", "Busy"], &["Closed"]).unwrap(),
            "Ticket.isLive row.status"
        );
        assert_eq!(
            call("statusOf row", &["Closed"], &["Open", "Busy"]).unwrap(),
            "not (Ticket.isLive (statusOf row))"
        );
        assert_eq!(call("status", &["Open"], &["Busy", "Closed"]), None);
    }
}
