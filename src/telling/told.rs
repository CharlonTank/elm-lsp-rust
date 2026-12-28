//! What a client has been told lately, and what it works on. An agent has the
//! types that it was shown in front of it, and reads them once. Of a long
//! function it reads what is about its work.

use lsp_types::Url;
use std::collections::{BTreeSet, HashMap, VecDeque};

use crate::workspace::Reader;

/// Behind how much text a type counts as forgotten: an agent lets go of the
/// start of a long conversation. The same for what it worked on, and the most
/// calls that this is taken from.
const REMEMBERED: usize = 200_000;
const REMEMBERED_WORK: usize = 100_000;
const WORK_CALLS: usize = 3;

#[derive(Debug, Default)]
pub(crate) struct Told {
    /// How much text it was told
    length: usize,
    /// Types by their names: the text, and how much had been told before it
    types: HashMap<String, (String, usize)>,
    /// Of the last calls that say what the client works on, how much had been
    /// told by then and the names, each with the file that it is looked for from
    work: VecDeque<(usize, Vec<(Url, String)>)>,
    /// The declarations that it was shown without some of their lines
    folded: BTreeSet<String>,
}

impl Told {
    /// Note the text of an answer
    pub(crate) fn note(&mut self, answer: &str) {
        self.length += answer.len();
    }

    pub(crate) fn add(&mut self, name: &str, text: &str) {
        let type_ = (text.to_string(), self.length);
        self.types.insert(name.to_string(), type_);
    }

    /// Whether the client has a type in front of it as it is now
    pub(crate) fn has(&self, name: &str, text: &str) -> bool {
        let told = self.types.get(name);
        told.is_some_and(|(known, at)| known == text && self.length - at < REMEMBERED)
    }

    /// Note what the client works on, by names that are looked for from a file
    pub(crate) fn works_on(&mut self, uri: &Url, names: &[String]) {
        let names = names.iter().map(|name| (uri.clone(), name.clone()));
        self.work.push_back((self.length, names.collect()));
        while self.work.len() > WORK_CALLS {
            self.work.pop_front();
        }
    }

    pub(crate) fn fold(&mut self, name: String) {
        self.folded.insert(name);
    }

    /// Who reads a declaration: what they work on, and what they are shown whole.
    /// Somebody who asks again for a declaration that was folded wants all of it.
    pub(crate) fn reader(&self) -> Reader {
        let recent = |(at, _): &&(usize, _)| self.length - at < REMEMBERED_WORK;
        let recent = self.work.iter().filter(recent);
        Reader {
            about: recent
                .flat_map(|(_, names)| names.iter().cloned())
                .collect(),
            whole: self.folded.iter().cloned().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_type_is_told_again_once_it_is_another_or_much_was_told_since() {
        let mut told = Told::default();
        let status = ("Ticket.Status", "type Status = Open");
        assert!(!told.has(status.0, status.1));
        told.add(status.0, status.1);
        assert!(told.has(status.0, status.1));
        assert!(!told.has(status.0, "type Status = Open | Closed"));
        assert!(!told.has("Other.Status", status.1));

        told.note(&"x".repeat(199_000));
        assert!(told.has(status.0, status.1));
        told.note(&"x".repeat(1_000));
        assert!(!told.has(status.0, status.1));
        told.add(status.0, status.1);
        assert!(told.has(status.0, status.1));
    }

    #[test]
    fn what_a_client_works_on_is_what_its_last_calls_were_about() {
        let file = |name: &str| Url::parse(&format!("file:///p/src/{name}.elm")).unwrap();
        let about = |told: &Told| -> Vec<(Url, String)> { told.reader().about };
        let named = |name: &str, what: &str| (file(name), what.to_string());
        let mut told = Told::default();
        assert!(about(&told).is_empty() && told.reader().whole.is_empty());
        told.works_on(&file("A"), &["Status".to_string(), "Kind".to_string()]);
        told.note(&"x".repeat(60_000));
        told.works_on(&file("B"), &["Ticket.status".to_string()]);
        let field = named("B", "Ticket.status");
        assert_eq!(
            about(&told),
            [named("A", "Status"), named("A", "Kind"), field.clone()]
        );
        told.note(&"x".repeat(60_000));
        assert_eq!(about(&told), [field]);
        for name in ["one", "two", "three"] {
            told.works_on(&file("C"), &[name.to_string()]);
        }
        assert_eq!(
            about(&told),
            ["one", "two", "three"].map(|name| named("C", name))
        );
        told.fold("Page.view".to_string());
        told.fold("Page.view".to_string());
        assert_eq!(told.reader().whole, ["Page.view"]);
    }
}
