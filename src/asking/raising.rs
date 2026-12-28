//! What a refactoring asks the agent about when it works on a draft, and what it
//! tells beside that. None of this does anything in a call that changes the files.

use lsp_types::{Range, Url};
use std::path::PathBuf;

use super::draft::{AsksFor, Subject};
use crate::failure::Outcome;
use crate::project::Project;
use crate::text::changes::places_of;
use crate::tools::work::Work;
use crate::wording::{in_files, name_from};
use crate::workspace::{AddedVariant, Changes, Companions, DeclarationsByFile, VariantPlace};

/// Code that somebody has to look at, and why
pub(crate) struct Place<'p> {
    pub uri: &'p Url,
    pub range: Range,
    pub why: String,
}

/// A type and the variant that it gets
pub(crate) struct NewVariant<'v> {
    /// The file of the type
    pub home: PathBuf,
    pub type_name: &'v str,
    pub name: &'v str,
    /// The names in the project that go with the other variants
    pub companions: Vec<Companions>,
}

/// The new code of a change
fn new_code(changes: &Changes) -> impl Iterator<Item = &str> {
    let edits = changes.values().flatten();
    edits.map(|edit| edit.new_text.as_str())
}

impl Work<'_> {
    pub(crate) fn note(&self, text: impl Into<String>) {
        if let Some(mut draft) = self.draft() {
            draft.note(text);
        }
    }

    /// Say that uses of a field can be missing from the change. The compiler finds
    /// them in a draft, where a change of the files is refused.
    pub(crate) fn note_doubt(&self, doubt: Option<&str>) {
        if let (Some(mut draft), Some(doubt)) = (self.draft(), doubt) {
            let doubt = doubt.replace(&format!("{}/", draft.root.display()), "");
            draft.note(format!("Left to the compiler: {doubt}"));
        }
    }

    /// The files that a change writes code of the agent into get the imports for it,
    /// and are formatted
    pub(crate) fn note_code_of_agent(&self, changes: &Changes) {
        if let Some(mut draft) = self.draft() {
            let paths = changes.keys().filter_map(|uri| uri.to_file_path().ok());
            draft.by_hand.extend(paths);
        }
    }

    /// Have the compiler say what is left, although questions are open
    pub(crate) fn needs_compiler(&self) {
        if let Some(mut draft) = self.draft() {
            draft.needs_compiler = true;
        }
    }

    /// Ask about code that a change leaves as it is. The Debug.todos of the change
    /// itself have the first numbers.
    pub(crate) fn ask_about_code(
        &self,
        project: &Project,
        changes: &Changes,
        places: Vec<Place>,
    ) -> Outcome<()> {
        if let Some(mut draft) = self.draft() {
            draft.reserve(new_code(changes));
        }
        for Place { uri, range, why } in places {
            let Ok(path) = uri.to_file_path() else {
                continue;
            };
            let text = self.text_of(project, &path)?;
            let span = places_of(&text, [range]).swap_remove(0);
            if let Some(mut draft) = self.draft() {
                draft.ask_about_code(&path, span, why, None, None);
            }
        }
        Ok(())
    }

    /// Ask about the places that name the other variants of a type which gets a new
    /// one, and which the compiler accepts as they are. The Debug.todos of the change
    /// itself have the first numbers.
    pub(crate) fn ask_about_variant(
        &self,
        project: &Project,
        added: NewVariant,
        found: &AddedVariant,
    ) -> Outcome<()> {
        let NewVariant {
            home,
            type_name,
            name,
            companions,
        } = added;
        if let Some(mut draft) = self.draft() {
            draft.needs_compiler |= !found.unhandled.is_empty();
            draft.reserve(new_code(&found.changes));
            draft.subject = Some(Subject {
                path: home.clone(),
                type_name: type_name.to_string(),
                variant: name.to_string(),
                companions,
                is_all: found.unhandled.is_empty(),
            });
        }
        for decision in &found.decisions {
            let Ok(path) = decision.uri.to_file_path() else {
                continue;
            };
            let text = self.text_of(project, &path)?;
            let Some(mut draft) = self.draft() else {
                return Ok(());
            };
            let from = decision.at;
            match &decision.place {
                VariantPlace::Names {
                    end,
                    variants,
                    is_list,
                    gives,
                    with_it,
                    asks,
                } => {
                    let asked = asks.iter().map(|asks| Range::new(asks.start, asks.end));
                    let ranges = [Range::new(from, *end)].into_iter().chain(asked);
                    let places = places_of(&text, ranges);
                    let span = places[0].clone();
                    let asks = asks.as_ref().zip(places.get(1));
                    let asks = asks.map(|(asks, place)| AsksFor {
                        place: place.start - span.start..place.end - span.start,
                        home: home.clone(),
                        type_name: type_name.to_string(),
                        value: asks.value.clone(),
                        of: asks.of.clone(),
                        not_of: asks.not_of.clone(),
                        qualifier: asks.qualifier.clone(),
                        is_of_several: variants.len() > 1,
                    });
                    let does = if *is_list { "lists" } else { "compares with" };
                    let outcome = match gives {
                        Some(true) => format!(": True for {name}"),
                        Some(false) => format!(": False for {name}"),
                        None => String::new(),
                    };
                    let offer = if with_it.is_some() { " (\"add\")" } else { "" };
                    let why = format!("{does} {}{outcome}{offer}", variants.join(", "));
                    draft.ask_about_code(&path, span, why, with_it.clone(), asks);
                }
                VariantPlace::TakenBy {
                    patterns,
                    indentation,
                    own_pattern,
                    partly,
                } => {
                    let at = places_of(&text, [Range::new(from, from)])[0].start;
                    let taken = (patterns.clone(), *partly, own_pattern.clone());
                    draft.ask_about_branch(&path, at, indentation.len(), taken);
                }
                VariantPlace::NamesAll { but, names } => {
                    let names = names.iter().map(|name| Range::new(*name, *name));
                    let places = places_of(&text, names);
                    let but = match but.is_empty() {
                        true => String::new(),
                        false => format!(" but {}", but.join(", ")),
                    };
                    let why = format!("names every other variant{but}");
                    let declaration = decision.declaration.clone();
                    draft.ask_about_declaration(&path, declaration, why, places);
                }
            }
        }
        for (about, declarations) in [
            (
                "Tests that name other variants too, which no question is about",
                &found.in_tests,
            ),
            (
                "Lists that name a few of the variants, which no question is about",
                &found.passed_over,
            ),
            (
                "Only give one of the variants as a value, so no question is about them",
                &found.given,
            ),
        ] {
            self.note_declarations(about, declarations);
        }
        Ok(())
    }

    /// Note something about declarations
    fn note_declarations(&self, about: &str, declarations: &DeclarationsByFile) {
        let Some(mut draft) = self.draft().filter(|_| !declarations.is_empty()) else {
            return;
        };
        let files = declarations.iter().filter_map(|(uri, names)| {
            let path = uri.to_file_path().ok()?;
            Some((name_from(&draft.root, &path), names.clone()))
        });
        let files = in_files(files.collect::<Vec<_>>());
        draft.note(format!("{about}: {files}"));
    }
}
