//! Putting the code that the agent gives into a draft: its answers to the questions, other
//! code that changes along, and what all of that needs of other modules

use lsp_types::{TextEdit, Url};
use regex::Regex;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use super::draft::{Question, Todos};
use super::marks::{readings, without_marks, without_marks_at};
use super::numbers::{from_ranges, in_ranges, not_numbers};
use super::rules::{call_of, names_in};
use super::Asking;
use crate::failure::{refused, Failure, Outcome};
use crate::files;
use crate::project::uri_of;
use crate::text::changes::{changes_of, Change};
use crate::text::code::{
    in_brackets, indented, is_blank, is_one_piece, stands_alone, without_margin,
};
use crate::wording::{listed, name_from, NAMES};
use crate::workspace::{needs_brackets_at, variant_rule, write_declarations, write_module, Wanted};

/// The columns that code is moved to the right by where it stands in other code
const INNER: usize = 4;

/// Code as an agent gives it, which can have marks of the questions that it copied along
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub(crate) struct Code(String);

impl Code {
    /// What it says, for code that is complete in itself
    fn whole(&self) -> String {
        without_marks(&self.0)
    }

    fn is(&self, word: &str) -> bool {
        self.whole() == word
    }

    /// Where it is in a text
    fn places_in(&self, text: &str) -> Vec<Range<usize>> {
        let places = readings(&self.0).into_iter();
        let mut places = places.map(|code| places_of(&code, text));
        places.find(|some| !some.is_empty()).unwrap_or_default()
    }
}

/// What changes in a file: code in the place of `old`, or whole declarations, imports, and
/// names to expose or to take out
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct CodeChange {
    old: Option<Code>,
    new: Option<Code>,
    source: Option<Code>,
    imports: Option<Vec<String>>,
    expose: Option<Vec<String>>,
    remove: Option<Vec<String>>,
    after: Option<String>,
}

/// Other code that changes along
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Edit {
    pub file: String,
    #[serde(flatten)]
    change: CodeChange,
}

/// An answer to a question
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum Answer {
    Code(Code),
    Full(Box<FullAnswer>),
}

/// Code with what else changes along, or the function to call, which is true for some
/// variants
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct FullAnswer {
    code: Option<Code>,
    rule: Option<String>,
    true_for: Option<Vec<String>>,
    #[serde(flatten)]
    change: CodeChange,
}

/// One answer for all of the questions that it names, or one for each
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum Given {
    One(Answer),
    Each(Vec<Answer>),
}

pub(crate) type Answers = BTreeMap<String, Given>;

impl Answer {
    /// Whether it is that word alone
    fn is(&self, word: &str) -> bool {
        matches!(self, Answer::Code(code) if code.is(word))
    }

    fn in_full(&self) -> FullAnswer {
        match self {
            Answer::Full(answer) => FullAnswer::clone(answer),
            Answer::Code(code) => FullAnswer {
                code: Some(code.clone()),
                ..FullAnswer::default()
            },
        }
    }
}

impl CodeChange {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The part that is about declarations and the head of the file, if there is one
    fn wanted(&self) -> Option<Wanted> {
        let is_for_place = Self {
            old: self.old.clone(),
            new: self.new.clone(),
            ..Self::default()
        };
        (*self != is_for_place).then(|| Wanted {
            source: self.source.clone().unwrap_or_default().whole(),
            imports: self.imports.clone().unwrap_or_default(),
            expose: self.expose.clone().unwrap_or_default(),
            remove: self.remove.clone().unwrap_or_default(),
            after: self.after.clone(),
        })
    }
}

/// Where some code is in a text. The agent reads code without its blank lines at times, and
/// has no eye for the ends of lines.
fn places_of(code: &str, text: &str) -> Vec<Range<usize>> {
    let Some(first) = code.chars().next().filter(|_| !is_blank(code)) else {
        return Vec::new();
    };
    let mut from = 0;
    let as_given = std::iter::from_fn(|| {
        let at = from + text[from..].find(code)?;
        // One place can reach into the next
        from = at + first.len_utf8();
        Some(at..at + code.len())
    });
    let places: Vec<Range<usize>> = as_given.collect();
    let lines = code.lines().filter(|line| !is_blank(line));
    let lines: Vec<String> = lines.map(|line| regex::escape(line.trim_end())).collect();
    if !places.is_empty() || !code.contains('\n') {
        return places;
    }
    let by_line = Regex::new(&lines.join(r"[ \t]*\r?\n(?:[ \t]*\r?\n)*"));
    by_line.map_or(Vec::new(), |by_line| {
        let found = by_line.find_iter(text);
        found.map(|found| found.range()).collect()
    })
}

/// The one place of some code: in the first of the stretches `near` that has it, or in the
/// whole text
fn only_place_of(old: &Code, text: &str, near: &[Range<usize>]) -> Outcome<Range<usize>> {
    let places = old.places_in(text);
    let within = |stretch: &Range<usize>| -> Vec<Range<usize>> {
        let is_there =
            |place: &&Range<usize>| place.start < stretch.end && stretch.start < place.end;
        places.iter().filter(is_there).cloned().collect()
    };
    let nearest = near.iter().map(within).find(|some| !some.is_empty());
    match nearest.as_ref().unwrap_or(&places).as_slice() {
        [] => refused("the code in old is not there"),
        [place] => Ok(place.clone()),
        _ => refused("the code in old is there more than once. Give more of it"),
    }
}

impl Asking<'_> {
    /// Put the answers into the draft, and `edits`, which have code for other places. Names of
    /// other modules are imported, and exposed where the draft has them. Returns what could not
    /// be taken, and why.
    pub(super) fn take_answers(&self, answers: Answers, edits: Vec<Edit>) -> Outcome<Vec<String>> {
        let asked: HashSet<usize> = self.draft().open().map(|one| one.number).collect();
        let refused = self.take(answers, edits)?;
        let mut draft = self.draft();
        let open = draft.open();
        let left = open.filter(|one| one.is_hole() && !asked.contains(&one.number));
        let left: Vec<usize> = left.map(|one| one.number).collect();
        if !left.is_empty() {
            draft.note(format!(
                "Each Debug.todo that you give is a question too, and no file is written before it has code: {}",
                in_ranges(&left)
            ));
        }
        draft.close_outdated();
        drop(draft);
        self.bring_in_step()?;
        self.expose_new_code()?;
        self.add_missing_imports()?;
        Ok(refused)
    }

    /// Do something in the draft, or leave that as it was and tell why not
    fn attempt(
        &self,
        refusals: &mut Vec<String>,
        what: &str,
        take: impl FnOnce() -> Outcome<()>,
    ) -> Outcome<bool> {
        let saved = self.draft().clone();
        match take() {
            Ok(()) => Ok(true),
            Err(Failure::Refused(reason)) if !self.work.call.is_cancelled() => {
                *self.draft() = saved;
                refusals.push(format!("{what} {reason}"));
                Ok(false)
            }
            Err(failure) => Err(failure),
        }
    }

    fn take(&self, answers: Answers, edits: Vec<Edit>) -> Outcome<Vec<String>> {
        let mut refusals = Vec::new();
        // A call without any answer has the compiler look again
        let is_code = |given: &Given| !matches!(given, Given::One(answer) if answer.is("keep"));
        let is_possible = answers.is_empty() || answers.values().any(is_code);
        self.draft().doubt_errors(!edits.is_empty() || is_possible);

        let mut given = Vec::new();
        for (key, answer) in &answers {
            match from_ranges(key) {
                Some(numbers) => given.push((format!("[{key}]"), numbers, answer)),
                None => refusals.push(not_numbers(key)),
            }
        }
        // A range can reach over questions that have an answer of their own beside it, or
        // from before
        given.sort_by_key(|(_, numbers, _)| (numbers.len(), numbers.first().copied()));
        // The function that several answers call is written once, before them
        let mut taken = Vec::new();
        for (key, numbers, answer) in given {
            if let Given::One(Answer::Full(answer)) = answer {
                if let Some(names) = &answer.true_for {
                    let write = || self.write_rule(&numbers, answer.rule.as_deref(), names);
                    if !self.attempt(&mut refusals, &key, write)? {
                        continue;
                    }
                }
            }
            taken.push((key, numbers, answer));
        }
        let mut answered = BTreeSet::new();
        for (key, numbers, answer) in taken {
            if let Given::Each(codes) = answer {
                if codes.len() != numbers.len() {
                    let (questions, codes) = (numbers.len(), codes.len());
                    refusals.push(format!(
                        "{key} these are {questions} question(s), with {codes} code(s) for them"
                    ));
                    continue;
                }
            }
            let (mut closed, mut unknown) = (Vec::new(), Vec::new());
            for (index, number) in numbers.iter().enumerate() {
                let (answer, is_for_many) = match answer {
                    Given::One(answer) => (answer, numbers.len() > 1),
                    Given::Each(answers) => (&answers[index], false),
                };
                let what = format!("[{number}]");
                if answered.contains(number) {
                    if !is_for_many {
                        refusals.push(format!("{what} there is another answer beside this one"));
                    }
                    continue;
                }
                // One for many is for those that are still open
                if is_for_many && !self.draft().is_open(*number) {
                    match self.question(*number) {
                        Ok(_) => closed.push(*number),
                        Err(_) => unknown.push(*number),
                    }
                    continue;
                }
                answered.insert(*number);
                self.attempt(&mut refusals, &what, || self.take_answer(*number, answer))?;
            }
            if matches!(answer, Given::One(answer) if answer.is("keep")) {
                continue;
            }
            if !closed.is_empty() {
                self.draft().note(format!(
                    "{key} leaves what was answered before as it is: {}. Such a question is answered anew by its own number",
                    in_ranges(&closed)
                ));
            }
            if !unknown.is_empty() {
                let unknown = in_ranges(&unknown);
                self.draft().note(format!(
                    "{key} names questions that are not there: {unknown}"
                ));
            }
        }
        for Edit { file, change } in edits {
            self.attempt(&mut refusals, &format!("{file}:"), || {
                self.rewrite(&self.module_named(&file)?, &change, &[])
            })?;
        }
        Ok(refusals)
    }

    /// The path of a module, or of one that is still to be made, by a path that an edit
    /// names. No build has any other file, so nobody would know whether that one compiles.
    fn module_named(&self, file: &str) -> Outcome<PathBuf> {
        if !file.ends_with(".elm") {
            return refused("is no Elm file");
        }
        let path = files::as_spelled(&files::absolute(self.project.root.join(file)));
        let path = self.project.place_of(path)?;
        self.project.check_known(&uri_of(&path)?)?;
        self.project.index(|index| index.module_name_at(&path))??;
        Ok(path)
    }

    /// Refuse to change a file that cannot be written once all is answered
    fn check_writable(&self, path: &Path) -> Outcome<()> {
        let draft = self.draft();
        files::check_writable([(path, draft.is_new(path))])
    }

    fn question(&self, number: usize) -> Outcome<Question> {
        self.draft().question(number).cloned()
    }

    /// Take an answer to a question, and what else changes with it
    fn take_answer(&self, number: usize, answer: &Answer) -> Outcome<()> {
        let question = self.question(number)?;
        let path = &question.path;
        if question.is_overtaken {
            return refused("somebody else has changed its code since you saw it, so look at it again. It is here once more");
        }
        let FullAnswer {
            code,
            rule,
            mut change,
            ..
        } = answer.in_full();
        let is = |word: &str| code.as_ref().is_some_and(|code| code.is(word));
        if is("keep") && change.is_empty() {
            return self.draft().keep(number);
        }
        self.check_writable(path)?;
        match rule {
            Some(_) if code.is_some() => return refused("give the rule or its code, not both"),
            Some(rule) => self.take_call(&question, &rule)?,
            None if is("keep") => self.draft().keep(number)?,
            None if is("add") => self.draft().extend(number)?,
            None => self.take_code(&question, code, &mut change)?,
        }
        if !change.is_empty() {
            let near = self.places_near(&self.question(number)?)?;
            self.rewrite(path, &change, &near)?;
        }
        self.draft().close(number);
        self.draft().by_hand.insert(path.clone());
        Ok(())
    }

    /// Take code for the place of a question, or have it be a part of what else changes
    fn take_code(
        &self,
        question: &Question,
        mut code: Option<Code>,
        change: &mut CodeChange,
    ) -> Outcome<()> {
        let is_declaration = question.declaration().is_some();
        if code.is_none() && change.is_empty() {
            return refused("the answer is empty. Give code, or \"keep\" to leave it as it is");
        }
        // The code of a place that is known needs no old
        if change.old.is_none() && !is_declaration {
            code = code.or(change.new.take());
        }
        let Some(code) = code else {
            return Ok(());
        };
        // New code for more than the question is about has the answer in it
        let is_part = match (&change.old, &question.span) {
            (Some(old), Some(span)) => {
                let places = old.places_in(&self.text(&question.path)?);
                let mut places = places.iter();
                places.any(|place| place.start <= span.start && span.end <= place.end)
            }
            _ => false,
        };
        if is_part {
            change.new.get_or_insert(code);
        } else if is_declaration {
            change.source.get_or_insert(code);
        } else {
            let code = self.as_placed(question, code.whole())?;
            self.draft().answer(question.number, &code)?;
        }
        Ok(())
    }

    /// Write the function that answers those of some questions which ask for the variants
    /// that it is true for, or for all others. It stands behind the type.
    fn write_rule(&self, numbers: &[usize], rule: Option<&str>, given: &[String]) -> Outcome<()> {
        let Some(rule) = rule else {
            return refused("trueFor needs rule, the name of the function that is True for these");
        };
        let names = names_in(given);
        if let Some(known) = self.draft().rules.get(rule) {
            let is_same = known.len() == names.len() && known.iter().all(|it| names.contains(it));
            return match is_same {
                true => Ok(()),
                false => refused(format!(
                    "{rule} is True for {} already. Give the one for {} another name",
                    known.join(", "),
                    names.join(", ")
                )),
            };
        }
        let asks = {
            let draft = self.draft();
            let mut open = draft.open().filter(|one| numbers.contains(&one.number));
            open.find_map(|one| {
                let asks = one.asks()?;
                call_of(asks, rule, &names).map(|_| asks.clone())
            })
        };
        let Some(asks) = asks else {
            return refused(format!(
                "none of these asks for {} or for all others. Give their code",
                names.join(", ")
            ));
        };
        let (home, type_name) = (&asks.home, asks.type_name);
        let text = self.text(home)?;
        let source = self
            .project
            .index(|index| variant_rule(&index.parser, &text, &type_name, rule, &names))??;
        let change = CodeChange {
            source: Some(Code(source)),
            after: Some(type_name),
            ..CodeChange::default()
        };
        self.rewrite(home, &change, &[])?;
        self.draft().rules.insert(rule.to_string(), names);
        Ok(())
    }

    /// Answer a question with a call of such a function
    fn take_call(&self, question: &Question, rule: &str) -> Outcome<()> {
        let names = self.draft().rules.get(rule).cloned();
        let Some(names) = names else {
            return refused(format!(
                "there is no rule {rule} yet. Say with trueFor which variants it is True for"
            ));
        };
        let Some(asks) = question.asks() else {
            return refused(format!(
                "it asks for more than the variants of a value, so {rule} cannot answer it. Give its code"
            ));
        };
        let Some(call) = call_of(asks, rule, &names) else {
            return refused(format!(
                "it is true for {}, which is neither what {rule} says nor the opposite. Give its code",
                listed(&asks.of, NAMES, "more")
            ));
        };
        let brackets = self.draft().brackets_around(question);
        if let Some(brackets) = brackets {
            if !self.needs_brackets(&question.path, brackets, &call)? {
                self.draft().take_brackets(question.number)?;
            }
        }
        self.draft().call_from(question.number, &call)
    }

    /// The code of an answer, in brackets where what stands around its place would tear it
    /// apart
    fn as_placed(&self, question: &Question, code: String) -> Outcome<String> {
        let written = without_margin(&code);
        if !question.is_value() || is_one_piece(&written) {
            return Ok(code);
        }
        let place = self.draft().place_of_answer(question)?;
        let text = self.text(&question.path)?;
        // A comment at the end of the code would take in what closes the place
        if stands_alone(&text, &place) && !written.contains("--") {
            return Ok(code);
        }
        let is_torn = self.needs_brackets(&question.path, place, &indented(&written, INNER))?;
        Ok(if is_torn { in_brackets(&written) } else { code })
    }

    /// Whether code needs brackets in the place of some other code of a file
    fn needs_brackets(&self, path: &Path, place: Range<usize>, code: &str) -> Outcome<bool> {
        let text = self.text(path)?;
        let needs = self
            .project
            .index(|index| needs_brackets_at(&index.parser, &text, place, code))?;
        Ok(needs.unwrap_or(false))
    }

    /// Where to look for the code that an answer names: in what the question is about, then
    /// in its declaration
    fn places_near(&self, question: &Question) -> Outcome<Vec<Range<usize>>> {
        let file = self.file(&question.path)?;
        let declaration = question.declaration_in(&file);
        let declaration = declaration.map(|index| file.stretch_of(&file.declarations[index]));
        Ok(question.span.iter().cloned().chain(declaration).collect())
    }

    /// Change a file of the draft: by new code in the place of `old`, which has to be there
    /// once, in one of the stretches `near` or in the file, or by the new source of top-level
    /// declarations, imports, and names to expose or to take out. A file that is not there
    /// becomes a new module with those declarations. One that comes without a change is there
    /// for its errors, which become questions.
    fn rewrite(&self, path: &Path, change: &CodeChange, near: &[Range<usize>]) -> Outcome<()> {
        let is_new = self.draft().text_of(path).is_none() && !path.exists();
        if change.old.is_none() && change.new.is_some() {
            return refused("new needs old, the code whose place it takes");
        }
        let source = change.source.as_ref();
        if source.is_some_and(|source| is_blank(&source.whole())) {
            return refused("the source is empty");
        }
        if is_new && (change.old.is_some() || source.is_none()) {
            return refused("there is no such file. For a new module, give its source");
        }
        if is_new {
            self.draft().start_from(path, None);
        }
        let text = self.text(path)?;
        if change.is_empty() {
            self.draft().to_mend.insert(path.to_path_buf());
            return Ok(());
        }
        self.check_writable(path)?;
        if let Some(old) = &change.old {
            let place = only_place_of(old, &text, near)?;
            let Code(given) = change.new.clone().unwrap_or_default();
            let new_text = without_marks_at(&text, &place, &given);
            let changes = vec![Change { place, new_text }];
            self.draft().change(path, changes, Todos::Ask);
        }
        if let Some(wanted) = change.wanted() {
            self.write_declarations(path, wanted)?;
        }
        self.draft().by_hand.insert(path.to_path_buf());
        Ok(())
    }

    fn write_declarations(&self, path: &Path, wanted: Wanted) -> Outcome<()> {
        let text = self.text(path)?;
        // A file that somebody made for it and left empty is as good as none
        let is_new = is_blank(&text);
        let written = self.project.index(|index| match is_new {
            true => {
                let name = index.module_name_at(path);
                let name = name.map_err(|error| error.to_string())?;
                write_module(&index.parser, &name, wanted)
            }
            false => write_declarations(&index.parser, &text, &wanted),
        })??;
        let names = written.replaced.iter().chain(&written.removed);
        let overtaken = self.overtaken.borrow();
        let overtaken = overtaken.get(path).into_iter().flatten();
        let overtaken: BTreeSet<&String> = overtaken.collect();
        let names: Vec<&String> = names.filter(|name| overtaken.contains(name)).collect();
        if !names.is_empty() {
            return refused(format!(
                "somebody else has changed {} since the draft was made. Look at the code again, and then give this",
                listed(&names, NAMES, "more")
            ));
        }
        let mut draft = self.draft();
        // What a new module begins with stands there before the rest is put into it
        let begins = written.begins.as_deref().unwrap_or(&text);
        if let Some(begins) = &written.begins {
            draft.hold(path, begins);
        }
        draft.change(path, changes_of(begins, &written.edits), Todos::Ask);
        let added = draft.added.entry(path.to_path_buf()).or_default();
        added.extend(written.added.iter().cloned());
        // The agent can have meant one that is there by another name
        if !is_new {
            let file = name_from(&self.project.root, path);
            draft.note_about(format!("New in {file}"), written.added);
        }
        draft.note_about("Now without a type annotation, as given", written.untyped);
        Ok(())
    }

    /// Have a module expose what the agent added to it and the draft names in other modules.
    /// It is new, so nobody has decided to keep it to its module.
    fn expose_new_code(&self) -> Outcome<()> {
        let added = self.draft().added.clone();
        for (path, names) in added {
            let others: Vec<PathBuf> = {
                let draft = self.draft();
                let others = draft.texts().map(|(other, _)| other);
                others.filter(|other| **other != path).cloned().collect()
            };
            if names.is_empty() || others.is_empty() {
                continue;
            }
            let uri = uri_of(&path)?;
            let others: Vec<Url> = others.iter().map(|it| uri_of(it)).collect::<Outcome<_>>()?;
            let names: Vec<String> = names.into_iter().collect();
            let entries = self
                .project
                .index(|index| index.unexposed(&uri, &names, &others))?;
            if entries.is_empty() {
                continue;
            }
            let change = CodeChange {
                expose: Some(entries.clone()),
                ..CodeChange::default()
            };
            self.rewrite(&path, &change, &[])?;
            let file = name_from(&self.project.root, &path);
            self.draft()
                .note_about(format!("Exposed in {file}"), entries);
        }
        self.bring_in_step()
    }

    /// Import what the agent's code names and its file does not know, where one module alone
    /// has it. Where several have, the error of the compiler comes with them. Code for several
    /// modules can name one of those by its name, which that one itself does not take.
    fn add_missing_imports(&self) -> Outcome<()> {
        let by_hand = self.draft().by_hand.clone();
        for path in by_hand {
            let text = self.text(&path)?;
            // A name that no module had can be in one that the draft has made since
            let is_known = {
                let draft = self.draft();
                let looked = draft.missing.get(&path);
                looked.is_some_and(|(looked, missing)| *looked == text && missing.is_empty())
            };
            if is_known {
                continue;
            }
            let (uri, base) = (uri_of(&path)?, self.draft().base_of(&path).cloned());
            let found = self
                .project
                .index(|index| index.unknown_names(&uri, &text, base.as_deref()))?;
            if !found.own.is_empty() {
                let edits = found.own.into_iter();
                let edits = edits.map(|range| TextEdit::new(range, String::new()));
                let changes = changes_of(&text, &edits.collect::<Vec<_>>());
                self.draft().change(&path, changes, Todos::Ask);
            }
            let missing = found.missing.into_iter();
            let (one, others): (Vec<_>, Vec<_>) = missing.partition(|it| it.imports.len() == 1);
            let mut imports: Vec<String> = one.into_iter().flat_map(|it| it.imports).collect();
            imports.sort();
            imports.dedup();
            if !imports.is_empty() {
                let change = CodeChange {
                    imports: Some(imports.clone()),
                    ..CodeChange::default()
                };
                self.rewrite(&path, &change, &[])?;
                let file = name_from(&self.project.root, &path);
                self.draft()
                    .note_about(format!("Imported in {file}"), imports);
            }
            let text = self.text(&path)?;
            self.draft().missing.insert(path, (text, others));
        }
        self.bring_in_step()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_found_without_its_blank_lines_and_with_other_line_ends() {
        let text = "a =\r\n    1\r\n\r\n\r\nb =\r\n    2\r\n\r\n\r\na =\r\n    1\r\n";
        let first_of = |code: &str| places_of(code, text).into_iter().next();
        assert_eq!(first_of("b =\n    2"), Some(16..26));
        assert_eq!(first_of("\n    1\nb =\n"), Some(5..19));
        assert_eq!(places_of("a =\n    1", text).len(), 2);
        assert_eq!(places_of("aa", "aaa"), [0..2, 1..3]);
        for nowhere in ["c", " \n", "", "b =\n    3"] {
            assert!(places_of(nowhere, text).is_empty(), "{nowhere:?}");
        }
        let old = Code("a =".to_string());
        let place = |near: &[Range<usize>]| only_place_of(&old, text, near);
        assert_eq!(place(&[16..20, 30..40]), Ok(32..35));
        assert!(place(&[]).is_err());
        assert!(place(std::slice::from_ref(&(16..20))).is_err());
    }

    #[test]
    fn answers_are_read_as_agents_give_them() {
        let given = serde_json::json!({
            "1": "«2: code»",
            "2": { "code": "x", "imports": ["Dict"] },
            "3-4": ["a", { "old": "b", "new": "c" }],
            "5": { "rule": "isX", "trueFor": ["A"] }
        });
        let answers: Answers = serde_json::from_value(given).unwrap();
        assert!(matches!(&answers["1"], Given::One(answer) if answer.is("code")));
        let full = |key: &str| match &answers[key] {
            Given::One(Answer::Full(answer)) => answer,
            _ => panic!("{answers:?}"),
        };
        assert!(full("2").code.as_ref().unwrap().is("x"));
        assert_eq!(full("2").change.wanted().unwrap().imports, ["Dict"]);
        assert!(matches!(&answers["3-4"], Given::Each(codes) if codes.len() == 2));
        assert_eq!(full("5").true_for.as_ref().unwrap(), &["A"]);
        assert!(full("5").change.is_empty() && full("5").change.wanted().is_none());
    }
}
