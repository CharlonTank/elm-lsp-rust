//! What the agent is shown of the questions of a draft

use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use super::draft::{About, Question};
use super::marks::marked;
use super::numbers::in_ranges;
use super::rules::alike;
use crate::groups::grouped;
use crate::text::file::FileText;
use crate::text::pieces::{strings_in, without_strings, Body, Piece, LINE_LENGTH};
use crate::wording::{cut, name_from};
use crate::workspace::DeclarationLines;

/// The most text of a message and of a type
const MESSAGE_LENGTH: usize = 1_800;
const SIGNATURE_LENGTH: usize = 160;

/// The most text that one answer holds. A harness cuts off what is longer, and the
/// questions behind it are shown once these are answered.
const ANSWER_LENGTH: usize = 40_000;

/// Up to how much text the questions get the lines around them too: an agent that has to
/// ask for code takes longer to do so than to read it. The most of those lines for one
/// question in a long declaration, and how little is missing of a declaration that is
/// shown whole in any case.
const SHOWN_LENGTH: usize = 12_000;
const AROUND_LENGTH: usize = 2_000;
const MISSING_LENGTH: usize = 200;

/// How much text there is for the declarations that the agent asks for, and the least of
/// one that is worth showing: of too many some are left for another call
const MORE_LENGTH: usize = 35_000;
const LEAST_LENGTH: usize = 2_000;

/// From how many declarations on that differ in their texts alone one is shown for all
const LEAST_FOLDED: usize = 3;

/// How many branches are shown above the one that a question is about
const BRANCHES_ABOVE: usize = 2;

/// The files that questions are about, as they are read
pub(super) type Files = HashMap<PathBuf, Arc<FileText>>;

/// The questions about a declaration, or one that is about none
struct Group<'q> {
    path: &'q Path,
    file: &'q FileText,
    declaration: Option<&'q DeclarationLines>,
    questions: Vec<&'q Question>,
    text: String,
    /// The part of the text that is code
    code: String,
    /// Whether that is all of the declaration
    is_whole: bool,
    /// Those that differ from this one in their texts alone, which it stands for
    others: Vec<Group<'q>>,
}

/// The questions as text, and what there is to know of it
pub(super) struct Described {
    pub text: String,
    /// The numbers of the questions that it has, and of those that did not fit into it
    pub shown: Vec<usize>,
    pub left: Vec<usize>,
    /// Whether it leaves out code
    pub is_partial: bool,
    /// The numbers of some that are alike but for their texts
    pub alike: Vec<usize>,
    /// The declarations whose code comes with a question
    declarations: HashSet<(PathBuf, String)>,
}

impl Described {
    /// Whether the agent sees the code of a declaration in a file
    pub(super) fn has(&self, path: &Path, name: &str) -> bool {
        let one = (path.to_path_buf(), name.to_string());
        self.declarations.contains(&one)
    }
}

/// The parts that say something, with something between each two
fn joined<S: AsRef<str>>(parts: impl IntoIterator<Item = S>, between: &str) -> String {
    let parts = parts.into_iter().filter(|part| !part.as_ref().is_empty());
    let mut all = String::new();
    for (index, part) in parts.enumerate() {
        if index > 0 {
            all.push_str(between);
        }
        all.push_str(part.as_ref());
    }
    all
}

/// Why the code of a question can have to be another one
fn why_asked(question: &Question) -> Option<String> {
    if !question.problems.is_empty() {
        let is_given = question.is_answered || question.why().is_some();
        return Some(match is_given {
            true => "what you gave does not compile".to_string(),
            false => "does not compile with this change".to_string(),
        });
    }
    question.reason()
}

/// What the compiler says, without its blank lines
fn messages_of(question: &Question) -> impl Iterator<Item = String> + '_ {
    question.problems.iter().map(|problem| {
        let message = format!("{}: {}", problem.title, problem.message);
        joined(cut(&message, MESSAGE_LENGTH).split('\n'), "\n")
    })
}

/// How much each of some texts gets of the room that they share, at `least` so much: a
/// short one what it needs, and the long ones the same
fn shares_of(lengths: &[usize], mut room: usize, least: usize) -> Vec<usize> {
    let mut shares = vec![0; lengths.len()];
    let mut by_length: Vec<usize> = (0..lengths.len()).collect();
    by_length.sort_by_key(|index| lengths[*index]);
    for (done, index) in by_length.into_iter().enumerate() {
        let part = room / (lengths.len() - done);
        shares[index] = lengths[index].min(part.max(least));
        room = room.saturating_sub(shares[index]);
    }
    shares
}

/// The strings of some code, without the numbers of its Debug.todos
fn texts_in(code: &str) -> Vec<&str> {
    let is_number = |text: &str| {
        let number = text.strip_prefix("\"?").and_then(|it| it.strip_suffix('"'));
        number.is_some_and(|it| it.parse::<usize>().is_ok())
    };
    let strings = strings_in(code).into_iter();
    strings.filter(|text| !is_number(text)).collect()
}

impl<'q> Group<'q> {
    fn has_errors(&self) -> bool {
        let mut questions = self.questions.iter();
        questions.any(|question| !question.problems.is_empty())
    }

    fn name(&self) -> Option<&'q str> {
        self.declaration
            .map(|declaration| declaration.name.as_str())
    }

    /// Itself and those that it stands for
    fn all(&self) -> impl Iterator<Item = &Group<'q>> {
        std::iter::once(self).chain(&self.others)
    }

    fn numbers(&self) -> Vec<usize> {
        let questions = self.all().flat_map(|one| &one.questions);
        questions.map(|question| question.number).collect()
    }

    /// The lines of the declaration
    fn lines(&self) -> Range<usize> {
        self.declaration
            .map_or(0..0, |it| it.start as usize..it.end as usize + 1)
    }

    /// How long the declaration is
    fn length(&self) -> usize {
        self.file.lines_of(self.lines()).len()
    }

    /// The code that is needed to answer a question, or `None` where there is none to show
    fn piece_for(&self, question: &Question) -> Option<Piece> {
        // The compiler's message has the code in it
        if !question.problems.is_empty() {
            return None;
        }
        let lines = self.file.lines();
        let body = self.declaration.map(|it| Body {
            code: it.code as usize,
            end: it.end as usize + 1,
        });
        let Some(span) = question.span.clone() else {
            return Some(lines.around_places(body?, question.places()));
        };
        let end = lines.count();
        let body = body.unwrap_or(Body { code: 0, end });
        Some(if question.is_branch() {
            let others = question.takers().get(1..).unwrap_or_default();
            lines.around_branch(lines.line_at(span.start), body.code, BRANCHES_ABOVE, others)
        } else if question.is_hole() {
            lines.around_value(span, body.code)
        } else {
            lines.around_code(span, body)
        })
    }

    /// The same for all of its questions
    fn piece(&self) -> Option<Piece> {
        let pieces = self.questions.iter().filter_map(|it| self.piece_for(it));
        pieces.reduce(|mut all, piece| {
            all.shown.extend(piece.shown);
            all.end = all.end.max(piece.end);
            all
        })
    }

    /// The code of its declaration that there is `room` for: all of it, or what the
    /// questions need and the lines around that. Tells whether it is all.
    fn piece_in(&self, room: usize) -> (Piece, bool) {
        let all = self.lines();
        let end = all.end;
        if self.length() <= room {
            let shown = all.collect();
            return (Piece { shown, end }, true);
        }
        let lines = self.file.lines();
        let mut shown = self.piece().unwrap_or_default().shown;
        for question in &self.questions {
            let place = question.span.as_ref().or(question.places().first());
            let code = self.declaration.map_or(0, |it| it.code as usize);
            let place = place.map_or(lines.start_of(code), |place| place.start);
            let room = room / self.questions.len();
            shown.extend(lines.around_place(all.clone(), place, room));
        }
        (Piece { shown, end }, false)
    }

    /// Where a question is and what it asks. One behind another leaves out the name of the
    /// declaration, and the type is there where new code has to fit it.
    fn title_of(&self, question: &Question, is_first: bool, is_typed: bool) -> String {
        let place = is_first.then(|| {
            let name = self.name().or(question.declaration().flatten());
            let needs_type = question.is_hole() || !question.problems.is_empty();
            let signature = self.declaration.and_then(|it| it.signature.as_ref());
            let signature = signature.filter(|_| needs_type && !is_typed);
            let signature = signature.map_or(String::new(), |signature| {
                format!(" : {}", cut(signature, SIGNATURE_LENGTH))
            });
            format!("{}{signature}", name.unwrap_or("above the declarations"))
        });
        let said: Vec<String> = place.into_iter().chain(why_asked(question)).collect();
        let said = match said.is_empty() {
            true => "here too".to_string(),
            false => said.join(", "),
        };
        format!("[{}] {said}", question.number)
    }

    /// Have its text be the questions, each on a line, and below them a piece of the code.
    /// Returns the text that it had.
    fn show(&mut self, piece: Option<&Piece>) -> String {
        let first = self.declaration.map(|it| it.start as usize);
        let is_typed = first.is_some_and(|it| piece.is_some_and(|piece| piece.shown.contains(&it)));
        let questions = self.questions.iter().enumerate();
        let titles = questions.flat_map(|(index, question)| {
            let title = self.title_of(question, index == 0, is_typed);
            std::iter::once(title).chain(messages_of(question))
        });
        let mark = |stretch| marked(&self.file.text, stretch, &self.questions);
        let code = piece.map_or(Vec::new(), |piece| self.file.lines().written(piece, mark));
        let code = code.join("\n");
        let text = joined(titles.chain([code.clone()]), "\n");
        self.code = code;
        std::mem::replace(&mut self.text, text)
    }

    /// Tell of those that it stands for, a line for each with its texts
    fn show_others(&mut self) {
        self.text += "\nThe same but for its texts:";
        for other in &self.others {
            let numbers = in_ranges(&other.numbers());
            let texts = cut(&texts_in(&other.code).join(", "), LINE_LENGTH);
            let texts = match texts.is_empty() {
                true => String::new(),
                false => format!(": {texts}"),
            };
            let name = other.name().unwrap_or_default();
            self.text += &format!("\n[{numbers}] {name}{texts}");
        }
    }
}

/// The questions about the same declaration together, by file, in the order of the first
/// ones, and those with errors in front: such as a type that is still to be written
fn groups_of<'q>(questions: &[&'q Question], files: &'q Files) -> Vec<Group<'q>> {
    let by_file = grouped(questions.iter().map(|question| (&question.path, *question)));
    let groups = by_file.into_iter().flat_map(|(path, questions)| {
        let file = &*files[path];
        let about = questions.into_iter().map(|question| {
            // One about no declaration is alone
            let declaration = question.declaration_in(file);
            (declaration.ok_or(question.number), question)
        });
        let groups = grouped(about).into_iter();
        groups.map(move |(declaration, questions)| Group {
            path,
            file,
            declaration: declaration.ok().map(|index| &file.declarations[index]),
            questions,
            text: String::new(),
            code: String::new(),
            is_whole: false,
            others: Vec::new(),
        })
    });
    let (mut in_order, others): (Vec<_>, Vec<_>) = groups.partition(Group::has_errors);
    in_order.extend(others);
    in_order
}

/// The groups with those that differ from another one of the same file in their texts
/// alone below that one: the same field in each language is read once, and the other
/// languages by their texts
fn folded(groups: Vec<Group>) -> Vec<Group> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        let number = Regex::new(r"«\d+");
        number.expect("an expression that is always the same")
    });
    let alike = grouped(groups.into_iter().enumerate().map(|(index, group)| {
        let is_alone = group.declaration.is_none() || group.code.is_empty() || group.has_errors();
        let key = match is_alone {
            true => Err(index),
            false => {
                let asked = group.questions.iter().map(|it| why_asked(it));
                let code = without_strings(&group.code);
                let code = NUMBER.replace_all(&code, "«").into_owned();
                Ok((group.path, asked.collect::<Vec<_>>(), code))
            }
        };
        (key, (index, group))
    }));
    let mut folded: Vec<(usize, Group)> = Vec::new();
    for (_, mut groups) in alike {
        if groups.len() >= LEAST_FOLDED {
            let others = groups.split_off(1).into_iter();
            if let Some((_, first)) = groups.first_mut() {
                first.others = others.map(|(_, group)| group).collect();
                first.show_others();
            }
        }
        folded.extend(groups);
    }
    folded.sort_by_key(|(index, _)| *index);
    folded.into_iter().map(|(_, group)| group).collect()
}

/// How long the text of each group can get where all of them have `room`: as long as its
/// declaration, or with a part of what the others leave
fn widths_in(groups: &[&mut Group], room: usize) -> Vec<usize> {
    let growths = groups
        .iter()
        .map(|group| group.length().saturating_sub(group.text.len()));
    let growths: Vec<usize> = growths.collect();
    let length: usize = groups.iter().map(|group| group.text.len()).sum();
    let shares = shares_of(&growths, room.saturating_sub(length), 0);
    let widths = groups.iter().zip(growths).zip(shares);
    let widths = widths.map(|((group, growth), share)| {
        let is_all = share == growth || growth <= MISSING_LENGTH;
        let growth = match is_all {
            true => growth,
            false => share.min(AROUND_LENGTH * group.questions.len()),
        };
        group.text.len() + growth
    });
    widths.collect()
}

/// Show more of the declarations, as far as there is room for that
fn widen(groups: &mut [Group], whole: bool) {
    let all: usize = groups.iter().map(|group| group.text.len()).sum();
    let can_be_wider = |group: &&mut Group| {
        let is_one = group.declaration.is_some() && group.others.is_empty();
        is_one && (whole || !group.has_errors())
    };
    let wide: Vec<&mut Group> = groups.iter_mut().filter(can_be_wider).collect();
    let others = all - wide.iter().map(|group| group.text.len()).sum::<usize>();
    let widths = match whole {
        true => {
            let lengths: Vec<usize> = wide.iter().map(|group| group.length()).collect();
            shares_of(&lengths, MORE_LENGTH, LEAST_LENGTH)
        }
        false => widths_in(&wide, SHOWN_LENGTH.saturating_sub(others)),
    };
    // No question is left out for the lines around another one
    let mut room = match whole {
        true => usize::MAX,
        false => ANSWER_LENGTH.saturating_sub(all),
    };
    for (group, width) in wide.into_iter().zip(widths) {
        let (piece, is_whole) = group.piece_in(width);
        let is_worth_it = width > group.text.len() + LINE_LENGTH / 4;
        if !is_whole && !whole && !is_worth_it {
            continue;
        }
        let code = group.code.clone();
        let text = group.show(Some(&piece));
        let room_with_it = room.saturating_add(text.len());
        if group.text.len() > room_with_it {
            (group.text, group.code) = (text, code);
            continue;
        }
        room = room_with_it - group.text.len();
        group.is_whole = is_whole;
    }
}

/// The questions as text, those about a declaration together, with the code that they need
/// and what there is room for around that. Those with an error have it in the message.
/// With `whole` set, the declarations share the room.
pub(super) fn describe_questions(
    questions: &[&Question],
    root: &Path,
    files: &Files,
    whole: bool,
) -> Described {
    let mut groups = groups_of(questions, files);
    for group in &mut groups {
        let piece = group.piece();
        group.show(piece.as_ref());
    }
    if !whole {
        groups = folded(groups);
    }
    widen(&mut groups, whole);

    let (mut parts, mut shown, mut left) = (Vec::new(), Vec::new(), Vec::new());
    let (mut length, mut path) = (0, None);
    for group in &groups {
        if length > 0 && length + group.text.len() > ANSWER_LENGTH {
            left.extend(group.numbers());
            continue;
        }
        parts.push(match path == Some(group.path) {
            true => String::new(),
            false => format!("\n{}", name_from(root, group.path)),
        });
        path = Some(group.path);
        parts.push(group.text.clone());
        length += group.text.len();
        shown.extend(group.numbers());
    }
    left.sort();
    let alike = groups.iter().find(|group| !group.others.is_empty());
    let mut alike = alike.map_or(Vec::new(), Group::numbers);
    alike.sort();
    let declared = groups.iter().flat_map(Group::all).filter_map(|group| {
        let name = group.name()?.to_string();
        Some((group.path.to_path_buf(), name))
    });
    Described {
        text: parts.join("\n").trim().to_string(),
        shown,
        left,
        is_partial: groups.iter().any(|group| !group.is_whole),
        alike,
        declarations: declared.collect(),
    }
}

/// How to answer the kinds of questions that there are
pub(super) fn how_to_answer(id: &str, questions: &[&Question], shown: &Described) -> String {
    let is_any = |is_one: &dyn Fn(&Question) -> bool| questions.iter().any(|one| is_one(one));
    let is_code = |one: &Question| one.is_value() && !one.is_hole();
    let mut ways: Vec<String> = Vec::new();
    if is_any(&|one| one.is_hole() && !one.is_value()) {
        let example = questions[0].number;
        ways.push(format!(
            "a branch: \"{example}\": \"its code\", or \"Pattern -> code\" to name what the variant holds"
        ));
    }
    if is_any(&|one| one.is_hole() && one.is_value()) {
        ways.push("a Debug.todo: the code that goes in its place".to_string());
    }
    if is_any(&|one| matches!(one.about, About::Branch { .. })) {
        ways.push(
            "a branch that takes it already: \"keep\", or the code of a branch of its own"
                .to_string(),
        );
    }
    if let Some(one) = questions.iter().find(|one| is_code(one)) {
        let add = match is_any(&|one| one.extended().is_some()) {
            true => "\"add\" where (\"add\") stands, to name the new one beside the others, ",
            false => "",
        };
        ways.push(format!(
            "an expression, as in «{}: ...»: \"keep\", {add}or the new code for it",
            one.number
        ));
    }
    let names_one = |one: &Question| one.declaration().flatten().is_some();
    if is_any(&|one| one.why().is_some() && names_one(one)) {
        ways.push("a declaration: \"keep\", or its new source".to_string());
    }
    if is_any(&|one| !one.problems.is_empty() && one.declaration().is_some()) {
        ways.push(
            "an error: {\"old\": \"...\", \"new\": \"...\"} for the code that changes, or the new source of the declaration"
                .to_string(),
        );
    }
    if !shown.alike.is_empty() {
        ways.push(format!(
            "several with a code for each, in their order: \"{}\": [\"...\", \"...\", ...]",
            in_ranges(&shown.alike)
        ));
    }
    let asking = alike(questions);
    if let Some((_, asks)) = asking.first() {
        let mut numbers: Vec<usize> = asking.iter().map(|(number, _)| *number).collect();
        numbers.sort();
        let numbers = in_ranges(&numbers);
        ways.push(format!(
            "{numbers} each ask whether it is one of {} or of {}. One rule can decide all of those that are about the same: \
             \"{numbers}\": {{\"rule\": \"isX\", \"trueFor\": {}}} writes that function beside {}, and calls it, or its opposite, in each place. \
             trueFor has the new variant too where it belongs there",
            asks.of.join(", "),
            asks.not_of.join(", "),
            serde_json::json!(asks.of),
            asks.type_name
        ));
    }
    let ways: String = ways.iter().map(|way| format!("- {way}\n")).collect();
    let more = match shown.is_partial {
        true => "\"more\": [3] shows a whole declaration, ",
        false => "",
    };
    format!(
        "Answer with elm_answer({{\"draft\": \"{id}\", \"answers\": {{...}}}}), by number, or by several (\"3\", \"5-9\", \"2,4-6\"):\n\
         {ways}An answer with imports: {{\"code\": \"...\", \"imports\": [\"Dict exposing (Dict)\"]}}. {more}\"edits\" changes other code along, \
         and another tool given \"draft\": \"{id}\" adds its change to this one."
    )
}
