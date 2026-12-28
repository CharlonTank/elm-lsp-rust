//! Finding the declaration that a client names, for a tool that takes its place

use regex::Regex;
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::LazyLock;

use crate::failure::{refused, Outcome};
use crate::parser::LocatedDeclaration;
use crate::text::code::is_upper_name;
use crate::tools::shape::Arguments;
use crate::tools::work::Work;

/// A module line up to the end of its name
static MODULE: LazyLock<Regex> = LazyLock::new(|| {
    let line = Regex::new(r"^\s*(?:port\s+)?module\s+([\p{L}\d_.]+)");
    line.expect("an expression that is always the same")
});

/// The declaration that a call is about
pub(super) struct Declaration {
    name: String,
    kinds: Vec<&'static str>,
    /// The type that a variant or a field is of, where the client says that
    container: Option<String>,
    /// Whether the tool is about a variant, which stands behind the "=" of its type
    is_variant: bool,
}

/// The argument of a tool that names a declaration, and what kinds that can be of. `None`
/// for a tool that takes no place.
fn declared_by(tool: &str) -> Option<(&'static str, Option<&'static str>)> {
    Some(match tool {
        "elm_rename" => ("old_name", None),
        "elm_rename_type" => ("old_name", Some("type")),
        "elm_rename_variant" => ("old_name", Some("variant")),
        "elm_rename_function" => ("old_name", Some("function")),
        "elm_rename_field" => ("old_name", Some("field")),
        "elm_remove_variant" | "elm_prepare_remove_variant" => ("variant_name", Some("variant")),
        "elm_remove_field" | "elm_prepare_remove_field" => ("field_name", Some("field")),
        "elm_move_function" => ("function_name", None),
        _ => return None,
    })
}

/// Whether a tool takes the place of a declaration that it names, so that a call can
/// leave the place out
pub(super) fn is_found(tool: &str) -> bool {
    declared_by(tool).is_some()
}

impl Declaration {
    /// The one that a call of a tool names. `given` has the names that the client uses.
    pub(super) fn of(tool: &str, arguments: &Arguments, given: &Arguments) -> Option<Self> {
        let (argument, kind) = declared_by(tool)?;
        let name = arguments.get(argument)?.as_str()?;
        let kinds = match (kind, is_upper_name(name), tool) {
            (Some(kind), ..) => vec![kind],
            (None, true, "elm_move_function") => vec!["type"],
            (None, false, "elm_move_function") => vec!["function"],
            (None, true, _) => vec!["type", "variant"],
            (None, false, _) => vec!["function", "field"],
        };
        let container = given.get("type").or_else(|| given.get("type_name"));
        let container = container.and_then(Value::as_str).map(str::trim);
        Some(Self {
            name: name.to_string(),
            kinds,
            container: container.filter(|it| !it.is_empty()).map(str::to_string),
            is_variant: tool.contains("variant"),
        })
        .filter(|declaration| !declaration.name.is_empty())
    }

    /// Put the place into the arguments of the call. It is found once the tool runs, in
    /// the file as the calls before left that, or as the draft has it that the tool
    /// works on.
    pub(super) fn place(&self, work: &Work, arguments: &mut Arguments) -> Outcome<()> {
        let Some(path) = arguments.get("file_path").and_then(Value::as_str) else {
            return Ok(());
        };
        let path = path.to_string();
        let number = |name: &str| arguments.get(name).and_then(Value::as_u64);
        let given = number("line").map(|line| (line as usize, number("character")));
        let near = match given {
            Some((line, character)) => {
                let text = work.open(&path)?.text;
                self.near(&text, line, character.map(|it| it as usize))
            }
            None => None,
        };
        let (line, character) = match near {
            Some(near) => near,
            None => {
                let (line, character) = self.declared_in(work, &path)?;
                (line, Some(character))
            }
        };
        arguments.insert("line".to_string(), line.into());
        match character {
            Some(character) => arguments.insert("character".to_string(), character.into()),
            None => arguments.remove("character"),
        };
        Ok(())
    }

    /// Where a line that the client gives has the name, or the line above it. `None`
    /// where that is the line of the module, whose name can be the same.
    fn near(
        &self,
        text: &str,
        line: usize,
        character: Option<usize>,
    ) -> Option<(usize, Option<usize>)> {
        let lines: Vec<&str> = text.split('\n').collect();
        if let Some(written) = lines.get(line) {
            if let Some(module) = MODULE.captures(written) {
                let is_same = module[1].rsplit('.').next() == Some(&self.name);
                if is_same && character.is_none_or(|character| character < module[0].len()) {
                    return None;
                }
            }
            let is_there = |at: &usize| {
                let behind = written.get(*at..);
                behind.is_some_and(|behind| behind.starts_with(&self.name))
            };
            if let Some(character) = character.filter(is_there).or_else(|| self.in_line(written)) {
                return Some((line, Some(character)));
            }
        }
        let above = line.checked_sub(1).filter(|_| character.is_none());
        let above = above.and_then(|above| Some((above, self.in_line(lines.get(above)?)?)));
        Some(match above {
            Some((above, character)) => (above, Some(character)),
            None => (line, character),
        })
    }

    /// Where a line has the name as a word of its own
    fn in_line(&self, line: &str) -> Option<usize> {
        let is_type = line.trim_start().starts_with("type ");
        let from = match is_type && self.is_variant {
            true => line.find('=').unwrap_or(0),
            false => 0,
        };
        let is_part = |letter: char| letter.is_alphanumeric() || letter == '_';
        let mut found = line[from..].match_indices(&self.name);
        let is_whole = |at: usize| {
            let before = line[..at].chars().next_back();
            let behind = line[at + self.name.len()..].chars().next();
            !before.is_some_and(is_part) && !behind.is_some_and(is_part)
        };
        found.find_map(|(at, _)| Some(from + at).filter(|at| is_whole(*at)))
    }

    /// Where the file declares the name
    fn declared_in(&self, work: &Work, path: &str) -> Outcome<(usize, usize)> {
        let (name, container) = (&self.name, self.container.as_deref());
        let file = work.open(path)?;
        let kinds: Vec<String> = self.kinds.iter().map(|kind| kind.to_string()).collect();
        let found = file.project.index(|index| {
            let (tree, text) = index.parse_uri(file.uri.as_str())?;
            let parser = &index.parser;
            Some(parser.locate_declarations(&tree, &text, name, &kinds, container))
        })?;
        let Some(found) = found else {
            return refused(format!(
                "Could not parse {path} to locate '{name}'. Pass 0-indexed line explicitly."
            ));
        };
        match found.as_slice() {
            [one] => Ok((one.line as usize, one.character as usize)),
            [] => {
                let scope = container.map_or(String::new(), |it| format!(" in '{it}'"));
                refused(format!(
                    "Could not find declaration of '{name}'{scope} in {path}. Pass 0-indexed line explicitly."
                ))
            }
            several => refused(format!(
                "Multiple declarations of '{name}' in {path} (0-indexed): {}",
                choices(several)
            )),
        }
    }
}

/// Where the declarations of a name are, and what tells them apart
fn choices(found: &[LocatedDeclaration]) -> String {
    let containers: BTreeSet<&str> = found
        .iter()
        .filter_map(|it| it.container.as_deref())
        .collect();
    let kinds: BTreeSet<&str> = found.iter().map(|it| it.kind).collect();
    let quoted = |names: &BTreeSet<&str>| {
        let names = names.iter().map(|name| format!("\"{name}\""));
        names.collect::<Vec<_>>().join(" or ")
    };
    let hint = match (containers.len(), kinds.len()) {
        (2.., _) => format!("Pass type ({})", quoted(&containers)),
        (_, 2..) => format!("Pass kind ({})", quoted(&kinds)),
        _ => "Pass exact 0-indexed line and char".to_string(),
    };
    let places = found.iter().map(|it| {
        let what = match &it.container {
            Some(container) => format!("{} in {container}", it.kind),
            None => it.kind.to_string(),
        };
        format!("line={} char={} ({what})", it.line, it.character)
    });
    format!("{}. {hint}.", places.collect::<Vec<_>>().join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn declaration(tool: &str, name: &str) -> Declaration {
        let arguments = json!({ "old_name": name, "variant_name": name, "function_name": name });
        let given = json!({ "type": " Color " });
        let object = |value: Value| value.as_object().unwrap().clone();
        Declaration::of(tool, &object(arguments), &object(given)).unwrap()
    }

    #[test]
    fn a_name_is_looked_for_on_the_given_line_and_above_it() {
        let text = "module Blue exposing (Blue)\n\n\ntype Blue = Bluer | Blue\n\n\nété = Blue\n";
        let blue = declaration("elm_rename", "Blue");
        assert_eq!(blue.kinds, ["type", "variant"]);
        assert_eq!(blue.container.as_deref(), Some("Color"));
        // The name of the module is not meant, but the list behind it can be
        assert_eq!(blue.near(text, 0, None), None);
        assert_eq!(blue.near(text, 0, Some(8)), None);
        assert_eq!(blue.near(text, 0, Some(22)), Some((0, Some(22))));
        assert_eq!(blue.near(text, 3, None), Some((3, Some(5))));
        assert_eq!(blue.near(text, 4, None), Some((3, Some(5))));
        // Columns count bytes
        assert_eq!(blue.near(text, 6, None), Some((6, Some(8))));
        assert_eq!(blue.near(text, 6, Some(8)), Some((6, Some(8))));
        assert_eq!(blue.near(text, 9, None), Some((9, None)));
        let variant = declaration("elm_remove_variant", "Blue");
        assert_eq!(variant.kinds, ["variant"]);
        assert_eq!(variant.near(text, 3, None), Some((3, Some(20))));
        assert_eq!(declaration("elm_move_function", "été").kinds, ["function"]);
    }

    #[test]
    fn several_declarations_are_told_apart() {
        let one = |line, kind, container: Option<&str>| LocatedDeclaration {
            line,
            character: 4,
            kind,
            container: container.map(str::to_string),
        };
        assert_eq!(
            choices(&[one(1, "field", Some("A")), one(5, "field", Some("B"))]),
            "line=1 char=4 (field in A), line=5 char=4 (field in B). Pass type (\"A\" or \"B\")."
        );
        assert_eq!(
            choices(&[one(1, "type", None), one(2, "variant", Some("A"))]),
            "line=1 char=4 (type), line=2 char=4 (variant in A). Pass kind (\"type\" or \"variant\")."
        );
        assert!(
            choices(&[one(1, "function", None), one(2, "function", None)])
                .ends_with("Pass exact 0-indexed line and char.")
        );
    }
}
