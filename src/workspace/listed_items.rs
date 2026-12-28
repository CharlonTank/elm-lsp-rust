//! Items in a list of their own kind, such as the fields of a record and the
//! variants of a type, and what goes with one that is taken out: a separator
//! beside it and the comments about it.

use tree_sitter::{Node, Point};

use super::variant_operations::{
    behind_the_line_comment, code_before, code_behind, code_bytes, code_end, is_comment,
};
use crate::parser::line_start;

/// What takes `item` out of its list: from where to where, and what comes
/// there. `None` where it is the only one.
pub(super) fn removal_from_others(
    item: Node,
    separator: &str,
    source: &str,
) -> Option<(Point, Point, String)> {
    let is_separator = |node: &Node| node.kind() == separator;
    let front = code_before(item).filter(is_separator);
    let back = code_behind(item).filter(is_separator);
    match front {
        Some(front) => removal_behind_another(item, front, back, source),
        None => removal_of_first(item, back?, source),
    }
}

/// The next item takes the place of the first one, with the comments above it
fn removal_of_first(item: Node, back: Node, source: &str) -> Option<(Point, Point, String)> {
    let next = start_of_next(item, back)?;
    let mut first = item;
    if !is_with_the_next(item, back) {
        while let Some(comment) = first.prev_sibling().filter(|node| is_comment(*node)) {
            first = comment;
        }
    }
    let start = first.start_position();
    let comments = lines_between(item, back, source);
    let margin = comments.len() - comments.trim_start().len();
    let margin = &comments[line_start(comments, margin)..margin];
    let left = comments.trim().lines().map(|line| {
        let line = line.strip_prefix(margin).unwrap_or(line);
        format!("{line}\n{}", " ".repeat(start.column))
    });
    Some((start, next, left.collect()))
}

/// The comment behind the item in front stays on its line
fn removal_behind_another(
    item: Node,
    front: Node,
    back: Option<Node>,
    source: &str,
) -> Option<(Point, Point, String)> {
    let before = code_before(front)?;
    let row = front.start_position().row;
    let ends_a_line = row == code_end(before).row && row < item.start_position().row;
    let next = back.and_then(|back| start_of_next(item, back));
    let is_titled = !lines_between(before, front, source).trim().is_empty();
    let (from, to) = match (back, next) {
        // What is behind such a separator is about the item in front of it
        (_, Some(next)) if ends_a_line => (item.start_position(), next),
        _ if ends_a_line => (code_end(before), code_end(item)),
        (Some(back), _) if is_titled && is_with_the_next(item, back) => {
            (front.start_position(), back.start_position())
        }
        _ => (
            behind_comments_of_line(before, source),
            behind_comments_of_line(item, source),
        ),
    };
    Some((from, to, String::new()))
}

/// Where the next item begins behind the separator, with the comments in front of
/// it. What follows a separator at the end of a line is about `item`.
fn start_of_next(item: Node, back: Node) -> Option<Point> {
    let next = code_behind(back)?.start_position();
    let row = back.start_position().row;
    let ends_a_line = row == code_end(item).row && row < next.row;
    let mut first = back.next_sibling()?;
    while ends_a_line && is_comment(first) && first.start_position().row == row {
        first = first.next_sibling()?;
    }
    Some(first.start_position())
}

/// Whether a comment above `item` can be the title of the items below it as
/// well: the next one comes on the line below, with no comment of its own
fn is_with_the_next(item: Node, back: Node) -> bool {
    back.start_position().row <= code_end(item).row + 1
}

/// The lines below an item down to the separator behind it, which can only
/// hold comments
fn lines_between<'s>(item: Node, back: Node, source: &'s str) -> &'s str {
    let between = &source[code_bytes(item).end..back.start_byte()];
    between.split_once('\n').map_or("", |(_, below)| below)
}

/// Where the code of a node ends, or the comments behind it on its last line
fn behind_comments_of_line(node: Node, source: &str) -> Point {
    let mut end = code_end(node);
    let line = source.lines().nth(end.row).unwrap_or("");
    while let Some(rest) = line.get(end.column..) {
        let comment = rest.trim_start();
        let Some(length) = comment
            .starts_with("{-")
            .then(|| comment.find("-}"))
            .flatten()
        else {
            break;
        };
        end.column += rest.len() - comment.len() + length + 2;
    }
    behind_the_line_comment(end, source)
}
