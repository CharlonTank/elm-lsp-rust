//! What the agent reads of a declaration, of the types that it names and of the
//! places that use it

use lsp_types::Url;
use regex::Regex;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use super::told::Told;
use crate::field_inference::is_ident_char;
use crate::groups::grouped;
use crate::text::code::block_end;
use crate::text::file::FileText;
use crate::wording::{cut, listed, name_of};
use crate::workspace::{Shown, ShownDeclaration, ShownUse};

/// The most text that one answer holds. Claude Code puts one of more than 50,000
/// characters into a file, which the agent then reads in pieces.
const ANSWER_LENGTH: usize = 40_000;
/// The most lines of a type that other code names, the most places that are
/// shown by their lines, the most text of one of those and of a line of code, and
/// the most names of something
const TYPE_LINES: usize = 40;
const PLACES: usize = 30;
const CODE_LENGTH: usize = 200;
const LINE_LENGTH: usize = 1_000;
const NAMES: usize = 40;
/// The length of a file from which on it is shown by what it declares
const LONG_FILE: usize = 30_000;

/// How much more text an answer can hold
struct Room(usize);

impl Room {
    fn behind(parts: &[String]) -> Self {
        let taken = parts.iter().map(String::len).sum();
        Room(ANSWER_LENGTH.saturating_sub(taken))
    }

    /// Whether there is room for a text, which it takes then
    fn takes(&mut self, text: &str) -> bool {
        let is_fitting = text.len() <= self.0;
        if is_fitting {
            self.0 -= text.len();
        }
        is_fitting
    }
}

/// The first lines of a text that begins behind the first `line` lines of a file:
/// as many as fit into an answer
fn first_lines(text: &str, file: &str, line: usize) -> String {
    let count = text.split('\n').count();
    let mut shown: Vec<String> = Vec::new();
    let mut length = 0;
    for one in text.split('\n') {
        let code = cut(one, LINE_LENGTH);
        length += code.len() + 1;
        if length > ANSWER_LENGTH {
            break;
        }
        shown.push(code);
    }
    let left = count - shown.len();
    let (from, to) = (line + shown.len() + 1, line + count);
    let shown = shown.join("\n");
    if left == 0 {
        return shown;
    }
    format!("{shown}\n… {left} more lines, which names: [\"{file}:{from}-{to}\"] shows")
}

/// The name that a line without a margin declares
fn declared_by(code: &str) -> &str {
    let keywords = ["type alias ", "type ", "port "];
    let behind = keywords.iter().find_map(|word| code.strip_prefix(word));
    let code = behind.unwrap_or(code);
    &code[..code.find(|c| !is_ident_char(c)).unwrap_or(code.len())]
}

/// A line of a file with the declaration that it stands in, unless it begins with
/// the name of that one
fn describe_line(use_: &ShownUse) -> String {
    let (declaration, code) = (use_.declaration.as_str(), use_.code.as_str());
    let within = match declaration.is_empty() || declared_by(code) == declaration {
        true => String::new(),
        false => format!(" {declaration}"),
    };
    format!("  {}{within}: {}", use_.line + 1, cut(code, CODE_LENGTH))
}

/// The first of many names
fn some<S: AsRef<str>>(names: &[S]) -> String {
    listed(names, NAMES, "others")
}

/// How often each of some names is there, the most frequent first
fn counted(names: impl Iterator<Item = String>) -> String {
    let mut names = grouped(names.map(|name| (name, ())));
    names.sort_by_key(|(_, times)| Reverse(times.len()));
    let names = names.iter();
    let names = names.map(|(name, times)| format!("{name} ({})", times.len()));
    some(&names.collect::<Vec<_>>())
}

/// The places that use something by their lines, or by their files where there are
/// many
fn describe_uses(root: &Path, one: &Shown) -> String {
    let (uses, part) = (&one.uses, one.part.as_deref());
    if uses.is_empty() {
        return format!("Nothing else in the project uses {}.", part.unwrap_or("it"));
    }
    let used = part.map_or("Used".to_string(), |part| format!("{part} is used"));
    let heading = format!("{used} in {} place(s)", uses.len());
    if uses.len() > PLACES {
        let name = part.unwrap_or(&one.declaration.name);
        let files = counted(uses.iter().map(|one| name_of(root, &one.uri)));
        let heading =
            format!("{heading}, which uses: [\"{name}\"] shows with the code around them: {files}");
        let mut variants = uses.iter().filter_map(|one| one.variant.clone()).peekable();
        return match part.is_none() && variants.peek().is_some() {
            true => format!("{heading}\nIts variants: {}", counted(variants)),
            false => heading,
        };
    }
    let mut told = vec![format!("{heading}:")];
    let mut file = None;
    for one in uses {
        if file != Some(&one.uri) {
            told.push(name_of(root, &one.uri));
        }
        file = Some(&one.uri);
        told.push(describe_line(one));
    }
    told.join("\n")
}

/// A type that other code names
struct Brief {
    /// How many lines are above it in its file
    line: usize,
    text: String,
    is_short: bool,
}

/// A declaration without the comment in front of it
fn without_comment(text: &str) -> &str {
    let is_commented = text.starts_with("{-|");
    let comment = block_end(text, 0).filter(|_| is_commented).unwrap_or(0);
    text[comment..].trim_start()
}

/// Whether a declaration is that of a type with variants
pub(crate) fn is_custom_type(text: &str) -> bool {
    let code = without_comment(text);
    code.starts_with("type ") && !code.starts_with("type alias ")
}

/// A type without its comment, and on one line where it is short
fn in_brief(type_: &ShownDeclaration) -> Brief {
    let text = type_.text.as_str();
    let code = without_comment(text);
    let above = text[..text.len() - code.len()].matches('\n').count();
    let lines: Vec<&str> = code.split('\n').collect();
    let in_one = lines.iter().map(|line| line.trim());
    let in_one = in_one.collect::<Vec<_>>().join(" ");
    let is_short = lines.len() <= 3 && in_one.len() <= CODE_LENGTH / 2 && !code.contains("--");
    Brief {
        line: type_.line as usize + above,
        text: if is_short { in_one } else { code.to_string() },
        is_short,
    }
}

/// What "…" stands for in declarations that are shown without some of their lines,
/// and how to have those
fn describe_folded(root: &Path, folded: &[&ShownDeclaration]) -> Option<String> {
    static LEFT_OUT: LazyLock<Regex> = LazyLock::new(|| {
        let left_out = r"(?m)… (\d+(?:-\d+)?)$";
        Regex::new(left_out).expect("an expression that is always the same")
    });
    let first = folded.first()?;
    let lines = LEFT_OUT.captures(&first.text)?.get(1)?.as_str();
    let names: Vec<&str> = folded.iter().map(|one| one.name.as_str()).collect();
    Some(format!(
        "… {lines} stands for those lines, which have nothing to do with what you work on. names: [\"{}:{lines}\"] shows them, and all of {} when you ask again.",
        name_of(root, &first.uri),
        names.join(", ")
    ))
}

/// Declarations as text. `before` has the parts of the answer that are there
/// already, and `told` the types that an earlier one has. A type that several
/// declarations name comes once, and a long one is named. Where not all fits into
/// an answer, the declarations come before the types and the places.
pub(crate) fn describe_shown(
    root: &Path,
    shown: &[Shown],
    before: &[String],
    told: &mut Told,
) -> String {
    let described = |uri: &Url, line: usize, text: &str| {
        let file = name_of(root, uri);
        format!("{file}:{}\n{}", line + 1, first_lines(text, &file, line))
    };
    let mut room = Room::behind(before);
    let mut seen: HashSet<String> = HashSet::new();
    let (mut left, mut folded) = (Vec::new(), Vec::new());
    let mut groups: Vec<(&Shown, Vec<String>)> = Vec::new();
    for one in shown {
        let declaration = &one.declaration;
        let name = declaration.full_name();
        // Two variants have one type
        let text = match seen.insert(name.clone()) {
            true => described(
                &declaration.uri,
                declaration.line as usize,
                &declaration.text,
            ),
            false => String::new(),
        };
        let is_first = groups.is_empty() && before.is_empty();
        let is_shown = room.takes(&text);
        if is_shown && declaration.is_folded {
            folded.push(declaration);
        } else if is_shown {
            told.add(&name, &declaration.text);
        }
        // The first one is there in any case, and can take all the room
        if is_shown || is_first {
            groups.push((one, vec![text]));
        } else {
            left.push(name);
        }
        if is_first && !is_shown {
            room = Room(0);
        }
    }

    let (mut left_types, mut told_types) = (Vec::new(), Vec::new());
    for (one, parts) in &mut groups {
        let mut short = Vec::new();
        for type_ in &one.types {
            let name = type_.full_name();
            if !seen.insert(name.clone()) {
                continue;
            }
            let brief = in_brief(type_);
            if !brief.is_short && told.has(&name, &type_.text) {
                told_types.push(name);
                continue;
            }
            let text = match brief.is_short {
                true => format!(
                    "{}:{} {}",
                    name_of(root, &type_.uri),
                    brief.line + 1,
                    brief.text
                ),
                false => described(&type_.uri, brief.line, &brief.text),
            };
            let lines = brief.text.split('\n').count();
            if lines > TYPE_LINES || !room.takes(&text) {
                left_types.push(format!("{name} ({lines} lines)"));
                continue;
            }
            told.add(&name, &type_.text);
            let shown = if brief.is_short {
                &mut short
            } else {
                &mut *parts
            };
            shown.push(text);
        }
        parts.push(short.join("\n"));
    }

    let mut left_uses = Vec::new();
    for (one, parts) in &mut groups {
        let text = describe_uses(root, one);
        if room.takes(&text) {
            parts.push(text);
        } else {
            left_uses.push(format!("{} ({})", one.name(), one.uses.len()));
        }
    }
    let and_more = |names: &[String], what: &str| match names.is_empty() {
        true => String::new(),
        false => format!("{what} {}", some(names)),
    };
    let mut told: Vec<String> = groups.into_iter().flat_map(|(_, parts)| parts).collect();
    told.extend(describe_folded(root, &folded));
    told.extend([
        and_more(&left, "Too long to show at once, so ask for these again:"),
        and_more(&left_types, "Types that they name, which names shows:"),
        and_more(
            &told_types,
            "Types that they name, which an earlier answer has and names shows again:",
        ),
        and_more(&left_uses, "Too long to show: the places that use"),
    ]);
    told.retain(|part| !part.is_empty());
    told.join("\n\n")
}

/// Lines that are asked for, from `first` to `last`, counted from 1
#[derive(Debug, PartialEq)]
pub(crate) struct LinesNamed {
    /// The file or the module that has them, if the name says it
    pub of: Option<String>,
    pub first: usize,
    pub last: usize,
}

/// What "120-300", "Page.Home:120" or "src/Page/Home.elm:120-300" asks for, and
/// nothing for the name of a declaration
pub(crate) fn lines_named(name: &str) -> Option<LinesNamed> {
    static LINES: LazyLock<Regex> = LazyLock::new(|| {
        let lines = r"^(?:(\S.*?):)?\s*([0-9]+)(?:\s*-\s*([0-9]+))?$";
        Regex::new(lines).expect("an expression that is always the same")
    });
    let found = LINES.captures(name.trim())?;
    let number = |index| Some(found.get(index)?.as_str().parse().unwrap_or(usize::MAX));
    let first: usize = number(2)?;
    Some(LinesNamed {
        of: found.get(1).map(|of| of.as_str().to_string()),
        first: first.max(1),
        last: number(3).unwrap_or(first),
    })
}

/// Lines of a file with its name
pub(crate) struct Stretch {
    pub file: String,
    pub text: Arc<str>,
    pub first: usize,
    pub last: usize,
}

impl Stretch {
    fn described(&self) -> String {
        let (file, first, last) = (&self.file, self.first, self.last);
        let lines = self.text.split('\n');
        let count = last.saturating_add(1).saturating_sub(first);
        let wanted = lines.skip(first - 1).take(count);
        let wanted: Vec<&str> = wanted.collect();
        if wanted.is_empty() {
            let count = self.text.split('\n').count();
            let asked = match first == last {
                true => first.to_string(),
                false => format!("{first}-{last}"),
            };
            return format!("{file} has {count} lines, and none of {asked}");
        }
        format!(
            "{file}:{first}\n{}",
            first_lines(&wanted.join("\n"), file, first - 1)
        )
    }
}

/// Stretches of lines as text, each below the name of its file, or why there is
/// none. Those that the answer has no room for are named, to be asked for again.
pub(crate) fn describe_lines(stretches: &[Result<Stretch, String>]) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut left = Vec::new();
    for stretch in stretches {
        let described = match stretch {
            Ok(stretch) => stretch.described(),
            Err(reason) => reason.clone(),
        };
        // The first one is there in any case
        if parts.is_empty() || Room::behind(&parts).takes(&described) {
            parts.push(described);
        } else if let Ok(Stretch {
            file, first, last, ..
        }) = stretch
        {
            left.push(format!("\"{file}:{first}-{last}\""));
        }
    }
    if !left.is_empty() {
        parts.push(format!(
            "Too long to show at once, so ask for these again: {}",
            left.join(", ")
        ));
    }
    parts
}

pub(crate) fn is_short(text: &str) -> bool {
    text.len() < LONG_FILE
}

/// What a file declares, each with its lines, and its type if it is a value that
/// has one. Of thousands of declarations only the names.
pub(crate) fn describe_outline(name: &str, file: &FileText) -> String {
    let lines = file.lines();
    let described = file.declarations.iter().map(|one| {
        let what = match &one.signature {
            Some(signature) => format!("{} : {signature}", one.name),
            None => {
                let line = lines.line(one.code as usize).trim_end();
                let head = line.find('=').map_or(line, |at| &line[..at]);
                head.trim_end_matches(' ').to_string()
            }
        };
        format!(
            "  {}-{} {}",
            one.code + 1,
            one.end + 1,
            cut(&what, CODE_LENGTH)
        )
    });
    let outline = described.collect::<Vec<_>>().join("\n");
    let said = if outline.len() < ANSWER_LENGTH {
        format!("declares\n{outline}")
    } else {
        let names = file.declarations.iter().map(|one| one.name.as_str());
        let names = names.collect::<Vec<_>>().join(", ");
        format!(
            "{} declarations\n{}",
            file.declarations.len(),
            cut(&names, ANSWER_LENGTH)
        )
    };
    format!(
        "{name} has {} lines and {said}\n\nAsk for those to read by their names.",
        lines.count()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_asked_for_by_their_numbers() {
        let of = |of: &str, first, last| LinesNamed {
            of: (!of.is_empty()).then(|| of.to_string()),
            first,
            last,
        };
        for (name, lines) in [
            ("120-300", of("", 120, 300)),
            (" 7 ", of("", 7, 7)),
            ("0-3", of("", 1, 3)),
            ("Page.Home:120", of("Page.Home", 120, 120)),
            ("src/Page/Home.elm: 1 - 2", of("src/Page/Home.elm", 1, 2)),
            ("2-99999999999999999999", of("", 2, usize::MAX)),
        ] {
            assert_eq!(lines_named(name), Some(lines), "{name}");
        }
        for name in ["Page.Home.view", "view2", "a:b", ""] {
            assert_eq!(lines_named(name), None, "{name}");
        }
    }

    #[test]
    fn a_text_that_is_too_long_says_how_to_have_the_rest() {
        let line = "x".repeat(999);
        let text = vec![line.as_str(); 50].join("\n");
        let shown = first_lines(&text, "src/A.elm", 10);
        assert_eq!(shown.matches(&line).count(), 40);
        assert!(shown.ends_with("\n… 10 more lines, which names: [\"src/A.elm:51-60\"] shows"));
        assert_eq!(first_lines("a\nb", "src/A.elm", 0), "a\nb");
        let stretch = |first, last| Stretch {
            file: "src/A.elm".to_string(),
            text: Arc::from("a\nb\nc"),
            first,
            last,
        };
        for last in [9, usize::MAX] {
            assert_eq!(stretch(2, last).described(), "src/A.elm:2\nb\nc");
        }
        assert_eq!(
            stretch(4, 9).described(),
            "src/A.elm has 3 lines, and none of 4-9"
        );
        assert_eq!(
            stretch(3, 2).described(),
            "src/A.elm has 3 lines, and none of 3-2"
        );
    }

    #[test]
    fn the_name_of_a_declaration_begins_its_line() {
        for (code, name) in [
            ("type alias User =", "User"),
            ("type User", "User"),
            ("port save : Value -> Cmd msg", "save"),
            ("view model =", "view"),
            ("    text label", ""),
        ] {
            assert_eq!(declared_by(code), name, "{code}");
        }
    }
}
