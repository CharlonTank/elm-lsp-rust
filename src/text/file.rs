//! The text of a file as the questions and the pieces of code need it

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use super::changes::line_starts;
use super::pieces::CodeLines;
use crate::parallel::locked;
use crate::parser::ElmParser;
use crate::workspace::{declaration_lines, DeclarationLines};

/// A text with where its lines begin, and its declarations by their lines
#[derive(Debug)]
pub(crate) struct FileText {
    pub text: Arc<str>,
    pub starts: Vec<usize>,
    pub declarations: Vec<DeclarationLines>,
}

impl FileText {
    pub(crate) fn read(text: Arc<str>) -> Self {
        let declarations = declaration_lines(&ElmParser::new(), &text).unwrap_or_default();
        Self {
            starts: line_starts(&text),
            text,
            declarations,
        }
    }

    pub(crate) fn lines(&self) -> CodeLines<'_> {
        CodeLines::known(&self.text, &self.starts)
    }

    /// The text of some lines, without the end of the last one
    pub(crate) fn lines_of(&self, lines: Range<usize>) -> &str {
        let last = lines.end.min(self.starts.len());
        let start = self.starts.get(lines.start).copied();
        let Some(start) = start.filter(|_| lines.start < last) else {
            return "";
        };
        &self.text[start..self.lines().end_of(last - 1)]
    }

    /// The text of a declaration, without the end of its last line
    pub(crate) fn code_of(&self, declaration: &DeclarationLines) -> &str {
        self.lines_of(declaration.start as usize..declaration.end as usize + 1)
    }

    /// The code of the declaration with a name, or what stands above the first one
    pub(crate) fn code_named(&self, name: Option<&str>) -> Option<&str> {
        let Some(name) = name else {
            return Some(self.head());
        };
        let declaration = self.declaration_named(name)?;
        Some(self.code_of(&self.declarations[declaration]))
    }

    /// The names of the declarations that are not the same in another text, or not there
    pub(crate) fn differing_from(&self, other: &Self) -> Vec<String> {
        fn by_name(file: &FileText) -> BTreeMap<&str, &str> {
            let declarations = file.declarations.iter();
            declarations
                .map(|one| (one.name.as_str(), file.code_of(one)))
                .collect()
        }
        let (own, others) = (by_name(self), by_name(other));
        let names: BTreeSet<&str> = own.keys().chain(others.keys()).copied().collect();
        let differing = names
            .into_iter()
            .filter(|name| own.get(name) != others.get(name));
        differing.map(str::to_string).collect()
    }

    /// What stands above the declarations
    pub(crate) fn head(&self) -> &str {
        let first = self.declarations.first();
        let end = first.map(|first| self.starts[first.start as usize]);
        &self.text[..end.unwrap_or(self.text.len())]
    }

    /// Which declaration has a name
    pub(crate) fn declaration_named(&self, name: &str) -> Option<usize> {
        self.declarations.iter().position(|one| one.name == name)
    }

    /// Where a declaration is in the text, up to where the line below it begins
    pub(crate) fn stretch_of(&self, declaration: &DeclarationLines) -> Range<usize> {
        let below = self.starts.get(declaration.end as usize + 1).copied();
        self.starts[declaration.start as usize]..below.unwrap_or(self.text.len())
    }

    /// Which declaration a place of the text is in
    pub(crate) fn declaration_around(&self, place: usize) -> Option<usize> {
        self.declaration_at(self.lines().line_at(place) as u32)
    }

    /// Which declaration a line stands in
    pub(crate) fn declaration_at(&self, line: u32) -> Option<usize> {
        let index = self.declarations.partition_point(|one| one.end < line);
        let declaration = self.declarations.get(index)?;
        (declaration.start <= line).then_some(index)
    }
}

/// Texts that were read this way, so that each is read once. A text is known by
/// where it is in memory, which it keeps as long as it is here.
#[derive(Debug, Default)]
pub(crate) struct FilesRead {
    known: Mutex<HashMap<usize, Arc<FileText>>>,
}

fn place_of(text: &Arc<str>) -> usize {
    text.as_ptr() as usize
}

impl FilesRead {
    pub(crate) fn of(&self, text: &Arc<str>) -> Arc<FileText> {
        if let Some(file) = locked(&self.known).get(&place_of(text)) {
            return Arc::clone(file);
        }
        let file = Arc::new(FileText::read(Arc::clone(text)));
        locked(&self.known).insert(place_of(text), Arc::clone(&file));
        file
    }

    /// Keep these texts, and let go of the others
    pub(crate) fn keep<'t>(&self, texts: impl Iterator<Item = &'t Arc<str>>) {
        let kept: HashSet<usize> = texts.map(place_of).collect();
        locked(&self.known).retain(|place, _| kept.contains(place));
    }
}
