//! All that uses some names, by the declaration that it is in: what an agent has
//! to read before it changes what the names stand for. Of each declaration there
//! are its type and the lines around the names.

use lsp_types::Url;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

use crate::groups::grouped;
use crate::parallel::in_parallel;
use crate::text::code::is_blank;
use crate::text::file::FileText;
use crate::text::pieces::{place_of_word, strings_in, without_strings, Body, Piece};
use crate::wording::{cut, in_files, name_of};
use crate::workspace::{Shown, ShownUse};

/// The most text of all the declarations, of the type of one, and of the strings
/// of one that is like another
const USES_LENGTH: usize = 40_000;
const SIGNATURE_LENGTH: usize = 160;
const STRINGS_LENGTH: usize = 200;
/// The most lines of one that is shown whole, and from how many on no more places
/// of one are shown
const WHOLE_LINES: usize = 10;
const MOST_LINES: usize = 60;

/// A declaration that uses some names, as the agent is told of it
struct User<'s> {
    uri: &'s Url,
    name: String,
    /// Its name and its type, if it says that
    type_: String,
    /// The lines around the names
    code: String,
    /// The strings in those
    strings: String,
    /// How many places in it use the names
    places: usize,
}

/// The places that use some names, as text
pub(crate) struct Around {
    pub text: String,
    /// The declarations that are there
    shown: HashSet<(Url, String)>,
}

impl Around {
    /// Whether the text has the code of a declaration in a file
    pub(crate) fn has(&self, uri: &Url, name: &str) -> bool {
        self.shown.contains(&(uri.clone(), name.to_string()))
    }
}

/// Declarations by their files, each once
fn named<'s>(root: &Path, declarations: impl IntoIterator<Item = (&'s Url, &'s str)>) -> String {
    let files = grouped(declarations).into_iter().map(|(uri, mut names)| {
        let mut known = HashSet::new();
        names.retain(|name| known.insert(*name));
        (name_of(root, uri), names)
    });
    in_files(files)
}

/// The places that use what is `shown`. `read` gives the text of a file. Where not
/// all of them fit, the short ones are there and the others are named. So are the
/// tests, unless nothing else uses it.
pub(crate) fn describe_around(
    root: &Path,
    shown: &[Shown],
    read: &(impl Fn(&Url) -> Option<Arc<FileText>> + Sync),
) -> Around {
    let uses = || shown.iter().flat_map(|one| &one.uses);
    let is_in_code = uses().any(|one| !one.in_tests);
    let users = users_of(shown, |one| one.in_tests != is_in_code, read);
    let declarations = users.len();
    let count: usize = users.iter().map(|user| user.places).sum();
    let alike: Vec<(String, Vec<User>)> = alike_ones(users)
        .into_iter()
        .map(|alike| (describe_alike(root, &alike), alike))
        .collect();

    // As many of them as fit, from the shortest on
    let mut by_length: Vec<usize> = (0..alike.len()).collect();
    by_length.sort_by_key(|index| alike[*index].0.len());
    let mut length = 0;
    let fitting = by_length.into_iter().take_while(|index| {
        length += alike[*index].0.len();
        length <= USES_LENGTH
    });
    let fitting: HashSet<usize> = fitting.collect();
    let (mut there, mut left) = (Vec::new(), Vec::new());
    for (index, (text, users)) in alike.iter().enumerate() {
        if fitting.contains(&index) {
            there.push((users[0].uri, text.as_str(), users));
        } else {
            left.extend(users.iter().map(|user| (user.uri, user.name.as_str())));
        }
    }

    let names: Vec<&str> = shown.iter().map(Shown::name).collect();
    let names = names.join(", ");
    let mut parts = vec![match count {
        0 => format!("Nothing else in the project uses {names}."),
        _ => format!("{names}: used in {count} place(s), in {declarations} declaration(s)."),
    }];
    let files = grouped(there.iter().map(|(uri, text, _)| (*uri, *text)));
    parts.extend(
        files
            .into_iter()
            .map(|(uri, texts)| format!("{}\n{}", name_of(root, uri), texts.join("\n\n"))),
    );
    if !left.is_empty() {
        parts.push(format!(
            "Too long to show at once, so ask for those to read by their names: {}",
            named(root, left)
        ));
    }
    let tests = uses().filter(|one| is_in_code && one.in_tests);
    let mut tests = tests
        .map(|one| (&one.uri, one.declaration.as_str()))
        .peekable();
    if tests.peek().is_some() {
        let it = if shown.len() > 1 { "them" } else { "it" };
        parts.push(format!("Tests that use {it} too: {}", named(root, tests)));
    }
    let shown = there.iter().flat_map(|(_, _, users)| users.iter());
    Around {
        text: parts.join("\n\n"),
        shown: shown
            .map(|user| (user.uri.clone(), user.name.clone()))
            .collect(),
    }
}

/// The declarations with the uses that are wanted
fn users_of<'s>(
    shown: &'s [Shown],
    is_wanted: impl Fn(&ShownUse) -> bool,
    read: &(impl Fn(&Url) -> Option<Arc<FileText>> + Sync),
) -> Vec<User<'s>> {
    let uses = shown.iter().flat_map(|one| {
        let uses = one.uses.iter().map(|use_| (&use_.uri, (one.name(), use_)));
        uses.filter(|(_, (_, use_))| is_wanted(use_))
    });
    let files = grouped(uses);
    let users = in_parallel(&files, |(uri, uses)| {
        let Some(file) = read(uri) else {
            return Vec::new();
        };
        let places = uses.iter().filter_map(|(name, use_)| {
            let name = use_.variant.as_deref().unwrap_or(name);
            Some((file.declaration_at(use_.line)?, (use_.line as usize, name)))
        });
        let users = grouped(places).into_iter();
        let users = users.map(|(index, places)| described(uri, &file, index, &places));
        users.collect::<Vec<User>>()
    });
    users.into_iter().flatten().collect()
}

/// A declaration with its type and the code around the places in it, which are
/// lines with a name on each, or all of its code where that is short
fn described<'s>(
    uri: &'s Url,
    file: &FileText,
    index: usize,
    places: &[(usize, &str)],
) -> User<'s> {
    let declaration = &file.declarations[index];
    let name = declaration.name.as_str();
    let lines = file.lines();
    let (first, end) = (declaration.code as usize, declaration.end as usize + 1);
    let signature = declaration.signature.as_ref();
    let type_ = signature.map(|type_| format!("{name} : {}", cut(type_, SIGNATURE_LENGTH)));
    // The code begins below the type
    let begins = |number: &usize| {
        let behind = lines.line(*number).strip_prefix(name);
        behind.is_some_and(|behind| !behind.trim_start().starts_with(':'))
    };
    let below = type_.as_ref().and_then(|_| (first..end).find(begins));
    let body = Body {
        code: below.unwrap_or(first),
        end,
    };
    let mut user = User {
        uri,
        name: name.to_string(),
        type_: type_.unwrap_or_default(),
        code: String::new(),
        strings: String::new(),
        places: places.len(),
    };
    let in_code = places.iter().filter(|(line, _)| *line >= body.code);
    let mut in_code = in_code.peekable();
    if in_code.peek().is_none() {
        return user;
    }

    let mut shown: BTreeSet<usize> = match end - body.code <= WHOLE_LINES {
        true => (body.code..end).collect(),
        false => BTreeSet::from([body.code]),
    };
    let mut left = 0;
    for (number, name) in in_code {
        if shown.contains(number) {
            continue;
        }
        if shown.len() >= MOST_LINES {
            left += 1;
            continue;
        }
        let line = lines.line(*number);
        let start = lines.start_of(*number) + place_of_word(line, name).unwrap_or(0);
        let place = start..(start + name.len()).min(lines.end_of(*number));
        shown.extend(lines.around(place, body).shown);
    }
    let piece = Piece { shown, end };
    let mut told = lines.written(&piece, |stretch| file.text[stretch].to_string());
    if left > 0 {
        told.push(format!("and {left} more place(s) in it"));
    }
    user.code = told.join("\n");
    user.strings = strings_in(&user.code).join(", ");
    user
}

/// The declarations with those together whose code is the same but for its strings
/// and their own name, as a condition that many views have
fn alike_ones(users: Vec<User>) -> Vec<Vec<User>> {
    let with_key = users.into_iter().enumerate().map(|(index, user)| {
        let code = without_strings(&user.code).replace(&user.name, "");
        // One without code is like no other
        let own = if is_blank(&code) { index + 1 } else { 0 };
        ((code, own), user)
    });
    let alike = grouped(with_key).into_iter();
    alike.map(|(_, users)| users).collect()
}

/// The first of some that are alike, and where the others are
fn describe_alike(root: &Path, alike: &[User]) -> String {
    let [first, others @ ..] = alike else {
        return String::new();
    };
    let named = |users: &[&User]| {
        let users = users.iter().map(|user| (user.uri, user.name.as_str()));
        named(root, users)
    };
    let (same, others): (Vec<&User>, Vec<&User>) = others
        .iter()
        .partition(|user| user.strings == first.strings);
    let mut told = vec![first.type_.clone(), first.code.clone()];
    if !same.is_empty() {
        told.push(format!("The same in {}", named(&same)));
    }
    if !others.is_empty() {
        told.push("The same but for its texts:".to_string());
    }
    told.extend(others.iter().map(|user| {
        let strings = cut(&user.strings, STRINGS_LENGTH);
        format!("- {}: {strings}", named(&[user]))
    }));
    told.retain(|part| !part.is_empty());
    told.join("\n")
}
