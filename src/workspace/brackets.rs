//! Brackets around code that goes into the place of other code.

use std::ops::Range;
use tree_sitter::Node;

use super::variant_operations::{code_before, code_behind, code_bytes};
use crate::elm_scan::scan_elm_decls;
use crate::parser::{child_of_kind, ElmParser};

/// How tightly the parts of code hold together: an operation by the precedence
/// of its operators, a call more than that, and all else as one piece
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Hold {
    Operators(u8),
    Call,
    Whole,
}

/// The operand of an operator, by where it stands
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Right,
}

/// The precedence of an operator, and its operand that can have others of the
/// same precedence in it without brackets
fn order_of(operator: &str) -> (Hold, Option<Side>) {
    let (precedence, side) = match operator {
        "<|" => (0, Some(Side::Right)),
        "|>" => (0, Some(Side::Left)),
        "||" => (2, Some(Side::Right)),
        "&&" => (3, Some(Side::Right)),
        "==" | "/=" | "<" | ">" | "<=" | ">=" => (4, None),
        "++" | "::" => (5, Some(Side::Right)),
        "|=" => (5, Some(Side::Left)),
        "+" | "-" | "|." => (6, Some(Side::Left)),
        "*" | "/" | "//" => (7, Some(Side::Left)),
        "</>" => (7, Some(Side::Right)),
        "^" => (8, Some(Side::Right)),
        "<?>" => (8, Some(Side::Left)),
        "<<" => (9, Some(Side::Left)),
        _ => (9, Some(Side::Right)),
    };
    (Hold::Operators(precedence), side)
}

/// The operators that give the same wherever the brackets between two of them are
const IN_ANY_ORDER: [&str; 7] = ["||", "&&", "++", "+", "*", "<<", ">>"];

/// An expression, as far as brackets around it go
struct Expression {
    hold: Hold,
    operators: Vec<String>,
    /// Whether all that follows it belongs to it, as to the body of a lambda
    is_open: bool,
}

impl Expression {
    fn read(code: &str) -> Self {
        let written = format!("it =\n    {code}\n");
        let tree = ElmParser::new().parse(&written);
        let body = tree
            .as_ref()
            .and_then(|tree| child_of_kind(tree.root_node(), "value_declaration"))
            .and_then(|declaration| declaration.child_by_field_name("body"));
        body.map_or(Self::held(Hold::Operators(0), true), |body| {
            Self::of(body, &written)
        })
    }

    fn held(hold: Hold, is_open: bool) -> Self {
        let operators = Vec::new();
        Expression {
            hold,
            operators,
            is_open,
        }
    }

    fn of(node: Node, source: &str) -> Self {
        match node.kind() {
            "if_else_expr" | "case_of_expr" | "let_in_expr" | "anonymous_function_expr" => {
                Self::held(Hold::Call, true)
            }
            "function_call_expr" | "negate_expr" => Self::held(Hold::Call, false),
            "bin_op_expr" => {
                let mut cursor = node.walk();
                let parts = node.children(&mut cursor);
                let parts: Vec<Node> = parts.filter(|part| !part.is_extra()).collect();
                let operators = parts.iter().filter(|part| part.kind() == "operator");
                let operators = operators.map(|it| source[it.byte_range()].to_string());
                let operators: Vec<String> = operators.collect();
                let loosest = operators.iter().map(|it| order_of(it).0).min();
                Expression {
                    hold: loosest.unwrap_or(Hold::Operators(0)),
                    operators,
                    is_open: parts
                        .last()
                        .is_some_and(|last| Self::of(*last, source).is_open),
                }
            }
            _ => Self::held(Hold::Whole, false),
        }
    }

    /// Whether it can be an operand of an operator as it is
    fn can_be(&self, side: Side, operator: &str) -> bool {
        let (beside, open_side) = order_of(operator);
        if self.hold != beside {
            return self.hold > beside;
        }
        let of_the_same = self.operators.iter().map(|it| (it, order_of(it)));
        let mut of_the_same = of_the_same.filter(|(_, (hold, _))| *hold == beside);
        of_the_same.all(|(it, (_, its_open_side))| {
            (it == operator && IN_ANY_ORDER.contains(&operator))
                || (its_open_side == open_side && open_side == Some(side))
        })
    }
}

/// Whether code needs brackets in the place of the nodes from one to another
/// beside it
pub(super) fn needs_brackets(first: Node, last: Node, source: &str, code: &str) -> bool {
    let fresh = Expression::read(code);
    match first.parent().map(|around| around.kind()) {
        Some("function_call_expr" | "field_access_expr" | "negate_expr") => {
            fresh.hold < Hold::Whole
        }
        Some("bin_op_expr") => {
            let can_be = |side, operator: Node| fresh.can_be(side, &source[operator.byte_range()]);
            let fits = code_before(first).is_none_or(|operator| can_be(Side::Right, operator))
                && code_behind(last)
                    .is_none_or(|operator| !fresh.is_open && can_be(Side::Left, operator));
            !fits
        }
        _ => false,
    }
}

/// Whether code needs brackets in a place of a text that holds an expression,
/// or some parts of an operation. `None` where nothing of that kind is there.
pub fn needs_brackets_at(
    parser: &ElmParser,
    text: &str,
    place: Range<usize>,
    code: &str,
) -> Option<bool> {
    // The declaration around the place is enough, and a long file takes a while to parse
    let around = scan_elm_decls(text).and_then(|scanned| {
        let mut spans = scanned.entries.into_iter().map(|entry| entry.span);
        spans.find(|span| span.start_byte <= place.start && place.end <= span.end_byte)
    });
    let (text, place) = match around {
        Some(span) => (
            &text[span.start_byte..span.end_byte],
            place.start - span.start_byte..place.end - span.start_byte,
        ),
        None => (text, place),
    };
    let tree = parser.parse(text)?;
    let root = tree.root_node();
    let within = root.named_descendant_for_byte_range(place.start, place.end)?;
    if code_bytes(within) != place && within.kind() == "bin_op_expr" {
        let mut cursor = within.walk();
        let parts: Vec<Node> = within.children(&mut cursor).collect();
        let first = parts.iter().find(|part| part.start_byte() == place.start);
        let last = parts
            .iter()
            .find(|part| code_bytes(**part).end == place.end);
        return Some(needs_brackets(*first?, *last?, text, code));
    }
    // A name is in several nodes, of which the outermost is the operand
    let node = std::iter::successors(Some(within), Node::parent)
        .take_while(|node| code_bytes(*node) == place)
        .last()?;
    Some(needs_brackets(node, node, text, code))
}

/// Code as an argument, in brackets where it needs them
pub(super) fn as_argument(code: &str) -> String {
    let code = code.trim();
    match Expression::read(code).hold {
        Hold::Whole => code.to_string(),
        _ => format!("({code})"),
    }
}

/// Code for the place of a node, in brackets where the code around the node
/// asks for them
pub(super) fn in_place_of(node: Node, source: &str, code: &str) -> String {
    match needs_brackets(node, node, source, code) {
        true => format!("({code})"),
        false => code.to_string(),
    }
}

/// The call of the function that stands at a node
pub(super) fn call_of(function: Node) -> Option<Node> {
    function
        .parent()
        .filter(|call| call.kind() == "function_call_expr")
        .filter(|call| call.child_by_field_name("target") == Some(function))
}

/// What that call gives it
pub(super) fn given_to(function: Node) -> Vec<Node> {
    call_of(function).map_or(Vec::new(), |call| {
        let mut cursor = call.walk();
        call.children_by_field_name("arg", &mut cursor).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::needs_brackets_at;
    use crate::parser::ElmParser;

    /// What becomes of a declaration when code goes into the place that stands
    /// between « and »
    fn placed(declaration: &str, code: &str) -> String {
        let (before, rest) = declaration.split_once('«').unwrap();
        let (held, behind) = rest.split_once('»').unwrap();
        let text = format!("module A exposing (..)\n\n\nit =\n    {before}{held}{behind}\n");
        let start = text.len() - 1 - behind.len() - held.len();
        let place = start..start + held.len();
        let parser = ElmParser::new();
        match needs_brackets_at(&parser, &text, place, code).unwrap() {
            true => format!("{before}({code}){behind}"),
            false => format!("{before}{code}{behind}"),
        }
    }

    #[test]
    fn code_gets_brackets_where_it_would_come_apart() {
        for (place, code, expected) in [
            // As an argument, a function and a record
            ("f «a.b» c", "g a", "f (g a) c"),
            ("f «a.b»", "c", "f c"),
            // Elm takes a minus sign right in front of a number for the number's
            ("f «a.b» c", "-1", "f -1 c"),
            ("«f» a", "\\b -> b", "(\\b -> b) a"),
            ("«a».b", "f c", "(f c).b"),
            // Beside operators, by their precedence
            (
                "«a == b» && c",
                "a == b || a == d",
                "(a == b || a == d) && c",
            ),
            ("«a == b» && c", "a == b && a == d", "a == b && a == d && c"),
            ("«a == b» && c", "List.member a b", "List.member a b && c"),
            ("«a == b» || c", "a == b && a == d", "a == b && a == d || c"),
            ("«a» == b", "a ++ c", "a ++ c == b"),
            ("«a» == b", "a == c", "(a == c) == b"),
            ("1 - «a»", "a - 1", "1 - (a - 1)"),
            ("1 + «a» * 2", "a + 1", "1 + (a + 1) * 2"),
            // Those of the same precedence, by the way in which they are read
            ("«a» |> f", "b |> g", "b |> g |> f"),
            ("a |> «f»", "g |> h", "a |> (g |> h)"),
            ("f <| «a»", "g <| b", "f <| g <| b"),
            ("f <| «a»", "b |> g", "f <| (b |> g)"),
            ("«a» - b", "c - d", "c - d - b"),
            ("a :: «b» :: c", "d :: e", "a :: (d :: e) :: c"),
            ("a ++ «b» ++ c", "d ++ e", "a ++ d ++ e ++ c"),
            // What takes in all that follows can stand at the end
            ("f <| «a»", "\\b -> b", "f <| \\b -> b"),
            ("«a» |> f", "\\b -> b", "(\\b -> b) |> f"),
            (
                "«a» ++ c",
                "b ++ if d then e else g",
                "(b ++ if d then e else g) ++ c",
            ),
            // Where nothing stands beside it
            ("( «a», b )", "f a", "( f a, b )"),
            (
                "if «a == b» then c else d",
                "a || b",
                "if a || b then c else d",
            ),
            ("f («a») b", "g a", "f (g a) b"),
            ("«a + b»", "\\b -> b", "\\b -> b"),
        ] {
            assert_eq!(placed(place, code), expected, "{code} in {place}");
        }
    }
}
