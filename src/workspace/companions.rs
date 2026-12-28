//! Names that go with the variants of a type and that nothing links to it: the
//! fields `ticketOpen` and `ticketClosed`, or the texts "is-open" and
//! "is-closed". The compiler says nothing about them when the type gets
//! another variant, and who searches for them reads half of the project.

use aho_corasick::{AhoCorasick, MatchKind};
use lsp_types::Url;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::resolve::variant_names;
use super::variant_operations::type_declaration;
use super::Workspace;
use crate::failure::{Failure, Outcome};
use crate::field_inference::is_ident_char;
use crate::parallel::in_parallel;

/// The most sets of names that are told
const MOST: usize = 12;
/// The shortest name of a variant that says something in another name
const LEAST_LETTERS: usize = 3;

/// Names that differ in the variant alone
#[derive(Debug, Clone, PartialEq)]
pub struct Companions {
    /// Each as it is written, a text with its quotes, in the order of the variants
    pub names: Vec<String>,
    /// The files that have several of them, those with the most first
    pub places: Vec<NamedIn>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NamedIn {
    pub uri: String,
    /// The top-level declarations with one of the names, in their order
    pub declarations: Vec<String>,
}

/// How a name has the letters of a variant
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Letters {
    /// `InProgress`
    Capitalized,
    /// `inProgress`, `in_progress` or `in-progress`
    Lower,
    /// `IN_PROGRESS`
    Capitals,
}

/// What stands around the variant in a name
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Around<'s> {
    is_text: bool,
    letters: Letters,
    before: &'s str,
    behind: &'s str,
}

/// The names of a file with the same around
#[derive(Debug, Default)]
struct InFile<'s> {
    file: usize,
    by_variant: BTreeMap<usize, BTreeSet<&'s str>>,
    declarations: Vec<&'s str>,
}

/// The variants of a type in all the ways that names have them
struct Variants {
    search: AhoCorasick,
    /// Of each way the index of the variant
    ways: Vec<(usize, Letters)>,
    /// How many variants a set of names has at least
    enough: usize,
}

/// The words of a name: "In" and "Progress" of `InProgress`, "PDF" and "File"
/// of `PDFFile`
fn words_of(name: &str) -> Vec<String> {
    let letters: Vec<char> = name.chars().collect();
    let mut words: Vec<String> = Vec::new();
    for (at, letter) in letters.iter().enumerate() {
        let is_behind_lower = at > 0 && !letters[at - 1].is_uppercase();
        let is_before_lower = letters.get(at + 1).is_some_and(|next| next.is_lowercase());
        let begins = letter.is_uppercase() && (is_behind_lower || is_before_lower);
        match words.last_mut() {
            Some(word) if !begins => word.push(*letter),
            _ => words.push(letter.to_string()),
        }
    }
    words
}

/// Some words as they stand in other names
fn ways_of(words: &[String]) -> BTreeMap<String, Letters> {
    let lower: Vec<String> = words.iter().map(|word| word.to_lowercase()).collect();
    let camel = lower.iter().take(1).chain(words.iter().skip(1));
    BTreeMap::from([
        (lower.join("_").to_uppercase(), Letters::Capitals),
        (words.concat(), Letters::Capitalized),
        (camel.cloned().collect(), Letters::Lower),
        (lower.join("_"), Letters::Lower),
        (lower.join("-"), Letters::Lower),
    ])
}

/// The words of each variant without those that all of them end with, as
/// `DraftEntry` and `PostedEntry` do. `None` where there are none, or nothing
/// but those.
fn without_common_end(variants: &[Vec<String>]) -> Option<Vec<Vec<String>>> {
    let first = variants.first()?;
    let is_common = |count: &usize| {
        let end = &first[first.len() - count..];
        variants
            .iter()
            .all(|words| words.len() > *count && words.ends_with(end))
    };
    let common = (1..first.len()).take_while(is_common).last()?;
    let own = variants
        .iter()
        .map(|words| words[..words.len() - common].to_vec());
    Some(own.collect())
}

impl Variants {
    fn of(variants: &[String]) -> Option<Self> {
        let whole: Vec<Vec<String>> = variants.iter().map(|name| words_of(name)).collect();
        let own = without_common_end(&whole).unwrap_or_default();
        let named = whole.iter().enumerate().chain(own.iter().enumerate());
        let named = named.filter(|(_, words)| words.concat().chars().count() >= LEAST_LETTERS);
        let ways = named.flat_map(|(index, words)| {
            let ways = ways_of(words).into_iter();
            ways.map(move |(text, letters)| (text, (index, letters)))
        });
        let (texts, ways): (Vec<String>, Vec<_>) = ways.unzip();
        let mut search = AhoCorasick::builder();
        let search = search.match_kind(MatchKind::LeftmostLongest).build(texts);
        Some(Variants {
            search: search.ok()?,
            ways,
            enough: variants.len().div_ceil(4).max(2),
        })
    }

    /// The sets of names in the text of a file that have enough of the variants
    fn in_text<'s>(&self, file: usize, text: &'s str) -> Vec<(Around<'s>, InFile<'s>)> {
        let mut found: HashMap<Around, Vec<(usize, &str, usize)>> = HashMap::new();
        for hit in self.search.find_iter(text) {
            let (variant, letters) = self.ways[hit.pattern()];
            if let Some((around, name)) = name_around(text, hit.start(), hit.end(), letters) {
                let of_it = found.entry(around).or_default();
                of_it.push((variant, name, hit.start()));
            }
        }
        let sets = found.into_iter().map(|(around, names)| {
            let mut set = InFile {
                file,
                ..InFile::default()
            };
            for (variant, name, _) in &names {
                set.by_variant.entry(*variant).or_default().insert(name);
            }
            if set.by_variant.len() >= self.enough {
                let mut declarations: Vec<&str> = Vec::new();
                for (_, _, at) in names {
                    let name = declaration_above(text, at).unwrap_or_default();
                    if !declarations.contains(&name) {
                        declarations.push(name);
                    }
                }
                set.declarations = declarations;
            }
            (around, set)
        });
        sets.filter(|(_, set)| !set.declarations.is_empty())
            .collect()
    }
}

/// The name that has a variant in it at a place of a text, and what is around
/// the variant there. It is `None` where that is a part of another word, a word
/// of a sentence, or the variant itself.
fn name_around(
    text: &str,
    start: usize,
    end: usize,
    letters: Letters,
) -> Option<(Around<'_>, &str)> {
    let (before, behind) = (&text[..start], &text[end..]);
    let is_torn = match letters {
        Letters::Capitalized => behind.starts_with(char::is_lowercase),
        Letters::Lower => {
            behind.starts_with(char::is_lowercase) || before.ends_with(char::is_alphanumeric)
        }
        Letters::Capitals => {
            behind.starts_with(char::is_alphanumeric) || before.ends_with(char::is_alphanumeric)
        }
    };
    if is_torn {
        return None;
    }
    // A dash joins what stands on both sides of it
    let is_of_name = |c: char| is_ident_char(c) || c == '-';
    let first = before.trim_end_matches(is_of_name).len();
    let last = text.len() - behind.trim_start_matches(is_of_name).len();
    let name = &text[first..last];
    if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
        return None;
    }
    let is_quoted = text[..first].ends_with('"') && text[last..].starts_with('"');
    let is_alone = name.len() == end - start;
    let gets_a_value = || letters == Letters::Lower && is_defined(&text[..first], &text[last..]);
    if is_alone && !is_quoted && !gets_a_value() {
        return None;
    }
    let around = Around {
        is_text: is_quoted || name.contains('-'),
        letters,
        before: &text[first..start],
        behind: &text[end..last],
    };
    Some((around, name))
}

/// Whether the name between two pieces of code gets its value or its type
/// there, as the fields of a record do
fn is_defined(before: &str, behind: &str) -> bool {
    let above = before.trim_end_matches(' ');
    let begins = above.is_empty() || above.ends_with(['\n', '{', ',']);
    let what = behind.trim_start_matches(' ');
    begins
        && [": ", "= ", "=\n"]
            .iter()
            .any(|mark| what.starts_with(mark))
}

/// The name of the top-level declaration that a place of a text is in
fn declaration_above(text: &str, at: usize) -> Option<&str> {
    let mut end = text[at..].find('\n').map_or(text.len(), |line| at + line);
    let line = loop {
        let line = text[..end].rfind('\n').map_or(0, |line| line + 1);
        if text[line..].starts_with(char::is_alphabetic) {
            break line;
        }
        end = line.checked_sub(1)?;
    };
    let mut words = text[line..].split(|c: char| !is_ident_char(c));
    words.find(|word| !matches!(*word, "" | "type" | "alias" | "port"))
}

impl Workspace {
    /// The names in the project that go with the variants of a type. Those of
    /// the tests are left out.
    pub fn companions(&self, uri: &Url, type_name: &str) -> Outcome<Vec<Companions>> {
        let unread = || Failure::from("The file could not be read");
        let (tree, source) = self.parse_uri(uri.as_str()).ok_or_else(unread)?;
        let declaration = type_declaration(&tree, &source, type_name)
            .ok_or_else(|| Failure::from(format!("The file declares no type {type_name}")))?;
        let Some(variants) = Variants::of(&variant_names(declaration, &source)) else {
            return Ok(Vec::new());
        };

        let is_test = self.is_test();
        let mut files: Vec<_> = self
            .iter_non_evergreen_modules()
            .filter(|(module, _)| !is_test(&module.path))
            .filter_map(|(_, uri)| Some((uri.to_string(), self.source_arc(uri.as_str())?)))
            .collect();
        files.sort_by(|(a, _), (b, _)| a.cmp(b));
        let texts: Vec<(usize, &str)> = files.iter().map(|(_, text)| &**text).enumerate().collect();
        let found = in_parallel(&texts, |(file, text)| variants.in_text(*file, text));
        let mut sets: HashMap<Around, Vec<InFile>> = HashMap::new();
        for (around, set) in found.into_iter().flatten() {
            sets.entry(around).or_default().push(set);
        }

        let words = words_of(type_name).into_iter();
        let words: Vec<String> = words.map(|word| word.to_lowercase()).collect();
        let told = sets.into_iter().map(|(around, mut places)| {
            places.sort_by_key(|set| (Reverse(set.by_variant.len()), set.file));
            let mut names: BTreeMap<usize, BTreeSet<&str>> = BTreeMap::new();
            for (variant, of_it) in places.iter().flat_map(|set| &set.by_variant) {
                names.entry(*variant).or_default().extend(of_it);
            }
            let beside = format!("{} {}", around.before, around.behind).to_lowercase();
            let is_about_type = words.iter().any(|word| beside.contains(word.as_str()));
            let written = |name: &str| match around.is_text {
                true => format!("\"{name}\""),
                false => name.to_string(),
            };
            let in_file = |set: &InFile| NamedIn {
                uri: files[set.file].0.clone(),
                declarations: set
                    .declarations
                    .iter()
                    .map(|name| name.to_string())
                    .collect(),
            };
            let rank = (Reverse(names.len()), !is_about_type, Reverse(places.len()));
            let companions = Companions {
                names: names.values().flatten().map(|name| written(name)).collect(),
                places: places.iter().map(in_file).collect(),
            };
            (rank, companions)
        });
        let mut told: Vec<_> = told.collect();
        told.sort_by(|(a, one), (b, other)| (a, &one.names).cmp(&(b, &other.names)));
        told.truncate(MOST);
        Ok(told.into_iter().map(|(_, companions)| companions).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::project;
    use super::*;
    use std::fs;

    #[test]
    fn the_words_of_a_name_are_told_apart() {
        assert_eq!(words_of("InProgress"), ["In", "Progress"]);
        assert_eq!(words_of("PDFFile"), ["PDF", "File"]);
        assert_eq!(words_of("TVA"), ["TVA"]);
        assert_eq!(words_of("Open"), ["Open"]);
        assert_eq!(words_of("Step2Done"), ["Step2", "Done"]);
    }

    /// The names that go with a type of these variants, each set on a line
    fn told(variants: &[&str], page: &str) -> Vec<String> {
        let (dir, mut workspace) = project(&[]);
        let file = dir.path().join("src/Status.elm");
        let variants = variants.join("\n    | ");
        let status =
            format!("module Status exposing (..)\n\n\ntype TicketStatus\n    = {variants}\n");
        fs::write(&file, status).unwrap();
        let page = format!("module Page exposing (..)\n\n\n{page}\n");
        fs::write(dir.path().join("src/Page.elm"), page).unwrap();
        workspace.initialize().unwrap();
        let uri = Url::from_file_path(&file).unwrap();
        let told = workspace.companions(&uri, "TicketStatus").unwrap();
        told.iter()
            .map(|one| {
                let of = |place: &NamedIn| {
                    let file = place.uri.rsplit('/').next().unwrap();
                    format!("{file} {}", place.declarations.join(" "))
                };
                let places: Vec<String> = one.places.iter().map(of).collect();
                format!("{}: {}", one.names.join(" "), places.join(", "))
            })
            .collect()
    }

    const STATUS: [&str; 3] = ["Open", "InProgress", "Closed"];

    #[test]
    fn names_that_go_with_the_variants_are_told_together() {
        assert_eq!(
            told(&STATUS, "type alias Texts =\n    { ticketOpen : String\n    , ticketInProgress : String\n    , ticketNew : String\n    }\n\n\nenglish : Texts\nenglish =\n    { ticketOpen = \"New\", ticketInProgress = \"Being done\" }"),
            ["ticketOpen ticketInProgress: Page.elm Texts english"]
        );
        assert_eq!(
            told(&STATUS, "f s =\n    [ class \"tag is-open\", class \"tag is-in-progress\" ]\n\n\ng =\n    \"is-closed\""),
            ["\"is-open\" \"is-in-progress\" \"is-closed\": Page.elm f g"]
        );
        assert_eq!(
            told(&STATUS, "read text =\n    case text of\n        \"open\" ->\n            1\n\n        \"in_progress\" ->\n            2\n\n        \"inProgress\" ->\n            2"),
            ["\"open\" \"inProgress\" \"in_progress\": Page.elm read"]
        );
        assert_eq!(
            told(&STATUS, "type alias Counts =\n    { open : Int, inProgress : Int }\n\n\ncount openTickets closedTickets =\n    { open = List.length openTickets, inProgress = 0 }"),
            ["openTickets closedTickets: Page.elm count", "open inProgress: Page.elm Counts count"]
        );
    }

    #[test]
    fn the_word_that_all_variants_end_with_can_be_missing_in_the_names() {
        let entries = ["DraftEntry", "PostedEntry", "CancelledEntry"];
        assert_eq!(
            told(
                &entries,
                "f isDraft isPosted =\n    [ \"draft-entry\", \"posted-entry\" ]"
            ),
            [
                "\"draft-entry\" \"posted-entry\": Page.elm f",
                "isDraft isPosted: Page.elm f"
            ]
        );
    }

    #[test]
    fn other_words_and_a_name_that_is_alone_are_no_such_names() {
        for page in [
            "f s =\n    [ Open, Closed, InProgress ]",
            "{-| Open or closed, in progress\n-}\nf =\n    \"Open the door, closed or in progress\"",
            "f openedAt closedLate =\n    reopen (disclosed openedAt)",
            "f isOpen =\n    isOpen",
            "f open closed =\n    open + closed",
        ] {
            assert_eq!(told(&STATUS, page), Vec::<String>::new(), "{page}");
        }
    }

    #[test]
    fn of_many_variants_more_have_to_be_in_the_names() {
        let kinds: Vec<String> = ('A'..'M').map(|letter| format!("Kind{letter}")).collect();
        let kinds: Vec<&str> = kinds.iter().map(String::as_str).collect();
        assert!(told(&kinds, "f isKindA isKindB =\n    1").is_empty());
        assert_eq!(told(&kinds, "f isKindA isKindB isKindC =\n    1").len(), 1);
    }
}
