//! What the compiler says about the project with a draft in it, and which of its errors the
//! change brings

use std::collections::{HashMap, HashSet};
use std::iter::repeat_n;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::draft::{Draft, Problem};
use super::Asking;
use crate::builds::{Asked, Builds};
use crate::diagnostics::NoVerdict;
use crate::draft::{counted, DraftProblem, Errors};
use crate::failure::{refused, Outcome};
use crate::groups::grouped;
use crate::later::Later;
use crate::parallel::{locked, STACK_SIZE};
use crate::project::Project;
use crate::service::Call;
use crate::tools::work::Work;
use crate::wording::{in_files, listed, name_from};
use crate::workspace::Checked;
use crate::writing::NewText;

/// How long a build may keep a call waiting. The first one of a large application, or one
/// that downloads packages, takes minutes.
const PATIENCE: Duration = Duration::from_secs(5 * 60);

/// How many files or modules a verdict names
const NAMED: usize = 3;

/// What the title of an error says where a name is missing
const NAMING_ERROR: &str = "NAMING ERROR";

/// The new texts of files
type Texts = Vec<(PathBuf, Arc<str>)>;

/// What the builds for a draft leave to its calls. All that is cloned from a draft has the
/// same of it.
#[derive(Debug, Default)]
pub(crate) struct Compiled {
    /// What the build that waits for its turn is to build
    ahead: Mutex<Option<Ahead>>,
    /// The errors of the project without the change, with its files in a state
    before: Mutex<Option<(String, Later<Errors>)>>,
}

/// A build that nobody waits for, so that the next one has little to do
#[derive(Debug)]
struct Ahead {
    with_change: crate::draft::Draft,
    without: crate::draft::Draft,
    /// What stands for the project's files that both are made from
    state: String,
    /// The files that the change is about
    near: HashSet<PathBuf>,
}

/// An error, with where it is
struct Found {
    path: PathBuf,
    at: usize,
    /// The declaration around it, or none above the first one
    name: Option<String>,
    around: Option<Range<usize>>,
    problem: DraftProblem,
    is_in_changed_code: bool,
}

pub(super) struct Verdict {
    /// The errors that are about no file
    pub outside: Vec<String>,
    /// Those that the project has without the change too
    before: Vec<Found>,
    built: Checked,
    /// The changed files that no build has
    beyond: Vec<PathBuf>,
    /// What stands for the project's files that were built
    pub state: String,
}

fn files_of(problems: &[DraftProblem]) -> impl Iterator<Item = PathBuf> + '_ {
    let uris = problems.iter().filter_map(|problem| problem.uri.as_ref());
    uris.filter_map(|uri| uri.to_file_path().ok())
}

fn errors_in(problems: &[DraftProblem]) -> Errors {
    counted(problems.iter().map(DraftProblem::signature))
}

/// Which of the errors with a change are those that were there `before` it. Where one more
/// reads like some of those, it is the one in code that the change touches.
fn from_before(found: &[Found], before: &Errors) -> Vec<bool> {
    let mut left = HashMap::clone(before);
    let mut is_from_before = vec![false; found.len()];
    let is_touched = |at: &usize| found[*at].is_in_changed_code;
    let (touched, others): (Vec<usize>, Vec<usize>) = (0..found.len()).partition(is_touched);
    for at in others.into_iter().chain(touched) {
        let count = left.get_mut(&found[at].problem.signature());
        if let Some(count) = count.filter(|count| **count > 0) {
            *count -= 1;
            is_from_before[at] = true;
        }
    }
    is_from_before
}

impl Compiled {
    /// Nobody waits for a build of the draft any more, or there is a better one
    pub(super) fn needs_none_ahead(&self) {
        locked(&self.ahead).take();
    }

    /// The errors of the project without the change, with its files in a state. One look at
    /// them is enough for all who ask.
    fn errors_before(
        &self,
        project: &Project,
        state: &str,
        build: impl FnOnce() -> Outcome<Vec<DraftProblem>>,
    ) -> Outcome<Errors> {
        let is_of_state = |known: &&(String, Later<Errors>)| known.0 == state;
        let known = locked(&self.before).as_ref().filter(is_of_state).cloned();
        // One that failed says nothing
        if let Some(errors) = known.as_ref().and_then(|(_, errors)| errors.wait()) {
            return Ok(Arc::clone(errors));
        }
        let (later, promise) = Later::promised();
        *locked(&self.before) = Some((state.to_string(), later));
        // A look that lets all others pass is not worth the wait before it begins
        let standing = project.errors_in(state).filter(Later::has_begun);
        let errors = match standing.as_ref().and_then(Later::wait) {
            Some(errors) => Arc::clone(errors),
            None => errors_in(&build()?),
        };
        promise.keep(Arc::clone(&errors));
        Ok(errors)
    }

    /// Have the compiler read the project with the change while the agent answers. It keeps
    /// what it has read, so that the build after the answers has only the rest to do. That
    /// one gives the verdict. An error that is far from the change has it look at the project
    /// without the change as well.
    fn build_ahead(&self, project: &Arc<Project>, builds: &Arc<Builds>) {
        let ready = || match locked(&self.ahead).take() {
            Some(ahead) => Ok(ahead),
            None => refused("Nobody waits for this build any more"),
        };
        let checked = Arc::clone(project);
        let build = move |ahead: Ahead| (checked.check(&ahead.with_change), ahead);
        let nobody = Call::default();
        let asked = asked_by(&nobody, project, true);
        let Ok(Some((Ok(problems), ahead))) = builds.run(&asked, ready, build) else {
            return;
        };
        let is_far = files_of(&problems).any(|path| !ahead.near.contains(&path));
        if is_far {
            // The next build that needs it asks again where this one fails
            let _ = self.errors_before(project, &ahead.state, || {
                build_once(&nobody, project, builds, || Ok(ahead.without))
            });
        }
    }
}

fn asked_by<'c>(call: &'c Call, project: &'c Project, is_ahead: bool) -> Asked<'c> {
    Asked {
        call,
        project: &project.root,
        is_ahead,
        patience: PATIENCE,
    }
}

/// Build the project with some texts in it, once the build has its turn. A refusal where
/// there is no verdict.
fn build_once(
    call: &Call,
    project: &Arc<Project>,
    builds: &Arc<Builds>,
    ready: impl FnOnce() -> Outcome<crate::draft::Draft>,
) -> Outcome<Vec<DraftProblem>> {
    let checked = Arc::clone(project);
    let asked = asked_by(call, project, false);
    let built = builds.run(&asked, ready, move |draft| checked.check(&draft))?;
    match built {
        Some(Ok(problems)) => Ok(problems),
        Some(Err(no_verdict)) => {
            let hint = match no_verdict {
                NoVerdict::NoCompiler => project.programs.hint(&["elm", "lamdera"]),
                NoVerdict::Other(_) => String::new(),
            };
            refused(format!("{no_verdict}{hint}"))
        }
        None => refused(format!(
            "The Elm compiler did not finish within {} minutes. It goes on, and the next compile of the project finds that work done.",
            PATIENCE.as_secs() / 60
        )),
    }
}

/// Make the drafts of a project ready while the agent reads its code. The compiler takes
/// minutes for a large application that it has not seen yet, and seconds for a change to it.
/// What it says about the project as it is tells later which errors a change brings.
pub(super) fn ready_for_drafts(work: &Work, root: &Path) -> Outcome<()> {
    let project = work.project(root)?;
    let (state, whole) = project.index(|index| (index.known_state(), index.draft_to_ready()))?;
    if project.errors_in(&state).is_some() {
        return Ok(());
    }
    let (later, promise) = Later::promised();
    project.has_errors(state, later);
    let Some(whole) = whole else {
        return Ok(());
    };
    let builds = Arc::clone(&work.service.builds);
    let build = move || {
        let checked = Arc::clone(&project);
        let ready = || {
            promise.begins();
            Ok(whole)
        };
        let nobody = Call::default();
        let asked = asked_by(&nobody, &project, true);
        let built = builds.run(&asked, ready, move |draft| checked.check(&draft));
        if let Ok(Some(Ok(problems))) = built {
            promise.keep(errors_in(&problems));
        }
    };
    let started = thread::Builder::new().stack_size(STACK_SIZE).spawn(build);
    started.map_err(|error| format!("Could not start a build: {error}"))?;
    Ok(())
}

/// What is missing, as the compiler says it on the first line. It is missing in every place
/// that names it.
fn missing_in(problem: &DraftProblem) -> Option<&str> {
    let is_missing = problem.title == NAMING_ERROR;
    problem.message.lines().next().filter(|_| is_missing)
}

/// The errors, with those of the same missing name as one, which says where the others are
fn once_each(found: Vec<Found>, root: &Path) -> Vec<Found> {
    let causes = found.into_iter().enumerate().map(|(index, one)| {
        let missing = missing_in(&one.problem).map(str::to_string);
        (missing.ok_or(index), one)
    });
    let once = grouped(causes).into_iter().filter_map(|(_, alike)| {
        let mut alike = alike.into_iter();
        let mut one = alike.next()?;
        let others: Vec<Found> = alike.collect();
        if !others.is_empty() {
            one.problem.message += &format!(
                "\nThe same in {} more place(s): {}",
                others.len(),
                places_of(others, root)
            );
        }
        Some(one)
    });
    once.collect()
}

/// The files that some errors are in, each with the declarations that have them
fn places_of(found: Vec<Found>, root: &Path) -> String {
    let by_file = grouped(found.into_iter().map(|one| (one.path, one.name)));
    in_files(by_file.into_iter().map(|(path, names)| {
        let names = grouped(names.into_iter().map(|name| (name, ()))).into_iter();
        let names = names.map(|(name, _)| name.unwrap_or("above the declarations".to_string()));
        (name_from(root, &path), names.collect())
    }))
}

impl Asking<'_> {
    pub(super) fn disk_state(&self) -> Outcome<String> {
        let state = self.project.change_index(|index| index.disk_state());
        state.ok_or_else(|| "The index of the project is gone. Repeat the call.".into())
    }

    /// Have the project looked at with the draft in it, and ask about its errors. `None`
    /// where the agent has something to do before there is a build. Open questions wait for
    /// none, unless the compiler knows of more of them, and none is made of a draft that is
    /// incomplete, because an answer could not be taken.
    pub(super) fn verdict(&self, is_incomplete: bool) -> Outcome<Option<Verdict>> {
        let is_open = {
            let draft = self.draft();
            let has_questions = draft.open().next().is_some();
            has_questions && !draft.needs_compiler
        };
        if is_incomplete || is_open {
            self.build_ahead()?;
            return Ok(None);
        }
        let verdict = self.compile()?;
        self.draft().needs_compiler = false;
        Ok(Some(verdict))
    }

    /// The texts with the change that the compiler reads, and those without it
    fn texts_to_build(&self) -> (Texts, Texts) {
        let draft = self.draft();
        let owned = |(path, text): (&PathBuf, &Arc<str>)| (path.clone(), Arc::clone(text));
        let changed = draft.files().into_iter().filter(NewText::is_change);
        let without = changed.filter_map(|file| Some((file.path, file.before?)));
        (draft.to_build().map(owned).collect(), without.collect())
    }

    fn build_ahead(&self) -> Outcome<()> {
        let (texts, bases) = self.texts_to_build();
        let near = {
            let draft = self.draft();
            let asked = draft.open().map(|question| question.path.clone());
            texts
                .iter()
                .map(|(path, _)| path.clone())
                .chain(asked)
                .collect()
        };
        let ahead = self.project.index(|index| Ahead {
            with_change: index.draft_of(texts),
            without: index.draft_of(bases),
            state: index.known_state(),
            near,
        })?;
        let compiled = Arc::clone(&self.draft().compiled);
        // One that waits for its turn builds what is there then
        if locked(&compiled.ahead).replace(ahead).is_some() {
            return Ok(());
        }
        let project = Arc::clone(&self.project);
        let builds = Arc::clone(&self.work.service.builds);
        let build = move || compiled.build_ahead(&project, &builds);
        // The next build has more to do where the system starts no thread
        let _ = thread::Builder::new().stack_size(STACK_SIZE).spawn(build);
        Ok(())
    }

    fn build(&self, texts: Texts) -> Outcome<(Vec<DraftProblem>, Vec<String>)> {
        // This one is as good as any that was to be made ahead of it
        self.draft().compiled.needs_none_ahead();
        let draft = self.project.index(|index| index.draft_of(texts))?;
        let modules = draft.modules.clone();
        let ready = || self.work.call.check().map(|()| draft);
        let Work { call, service, .. } = &self.work;
        let built = build_once(call, &self.project, &service.builds, ready);
        match built {
            Ok(problems) => Ok((problems, modules)),
            Err(failure) => {
                let id = &self.draft().id;
                refused(format!(
                    "{failure}\nNothing is written. Draft {id} keeps all that was answered, and elm_answer({{\"draft\": \"{id}\"}}) compiles it again."
                ))
            }
        }
    }

    /// Compile the project with the draft in it, and ask about each error that the change
    /// brings
    fn compile(&self) -> Outcome<Verdict> {
        let state = self.project.index(|index| index.known_state())?;
        let (texts, bases) = self.texts_to_build();
        let changed = texts.iter().map(|(path, _)| path.clone()).collect();
        let (problems, modules) = self.build(texts)?;
        let broken: Vec<PathBuf> = files_of(&problems).collect();
        let (built, beyond) = self.project.index(|index| {
            let beyond = index.beyond_builds(changed);
            (index.checked_of(modules, &broken), beyond)
        })?;
        self.draft().forget_problems();
        let (about_files, outside): (Vec<_>, Vec<_>) =
            problems.into_iter().partition(|one| one.uri.is_some());
        let found = about_files.into_iter().map(|one| self.locate(one));
        let found: Vec<Found> = found.collect::<Outcome<Vec<_>>>()?;

        // An error in code that the change leaves alone can come from the change, or have
        // been there before
        let compiled = Arc::clone(&self.draft().compiled);
        let is_unclear = {
            let draft = self.draft();
            let mut found = found.iter();
            found.any(|one| !one.is_in_changed_code && !draft.to_mend.contains(&one.path))
        };
        let is_known = || {
            let before = locked(&compiled.before);
            before.as_ref().is_some_and(|(known, _)| *known == state)
        };
        let known = match is_unclear || is_known() {
            true => compiled.errors_before(&self.project, &state, || {
                self.build(bases).map(|(problems, _)| problems)
            })?,
            false => Errors::default(),
        };
        let mut draft = self.draft();
        let mut is_from_before = from_before(&found, &known).into_iter();
        let (before, found): (Vec<_>, Vec<_>) = found.into_iter().partition(|one| {
            is_from_before.next() == Some(true) && !draft.to_mend.contains(&one.path)
        });
        // What is asked about a declaration comes before its errors, except for those in
        // code that was given
        let is_due = |one: &Found| {
            let (path, name, around) = (&one.path, one.name.as_deref(), one.around.as_ref());
            !draft.is_asked_about(path, name, around) || draft.is_in_answer(path, one.at)
        };
        let due = found.into_iter().filter(is_due).collect();
        for one in once_each(due, &self.project.root) {
            let problem = with_imports(&draft, &one);
            draft.ask_about_problem(&one.path, one.at, one.name.as_deref(), one.around, problem);
        }
        let unreached: HashSet<&Path> = built.unreached.iter().map(PathBuf::as_path).collect();
        draft.settle_problems(|path| unreached.contains(path));
        let outside = outside
            .iter()
            .map(|one| format!("{}: {}", one.title, one.message));
        Ok(Verdict {
            outside: outside.collect(),
            before,
            built,
            beyond,
            state,
        })
    }

    /// Where an error is
    fn locate(&self, problem: DraftProblem) -> Outcome<Found> {
        let path = problem.uri.as_ref().and_then(|uri| uri.to_file_path().ok());
        let path = path.unwrap_or_default();
        let file = self.file(&path)?;
        let start = problem.range.start;
        let declaration = file.declaration_at(start.line);
        let declaration = declaration.map(|index| &file.declarations[index]);
        let name = declaration.map(|declaration| declaration.name.clone());
        let around = declaration.map(|declaration| file.stretch_of(declaration));
        // The compiler counts a column in characters
        let line = start.line as usize;
        let column = file.lines_of(line..line + 1).char_indices();
        let column = column.map(|(at, _)| at).nth(start.character as usize);
        let lines = file.lines();
        let at = column.map_or(lines.end_of(line), |column| lines.start_of(line) + column);

        let draft = self.draft();
        let is_in_changed_code = match (draft.text_of(&path), draft.base_of(&path)) {
            (None, _) => false,
            (_, None) => true,
            (_, Some(base)) => {
                let base = draft.read.of(base);
                base.code_named(name.as_deref()) != file.code_named(name.as_deref())
            }
        };
        Ok(Found {
            path,
            at,
            name,
            around,
            problem,
            is_in_changed_code,
        })
    }

    /// What the compiler says about the project with the change, and what of the change it
    /// did not see
    pub(super) fn describe_verdict(&self, verdict: &Verdict) -> String {
        let built = self.describe_build(verdict);
        if verdict.beyond.is_empty() {
            return built;
        }
        let names = verdict.beyond.iter();
        let names = names.map(|path| name_from(&self.project.root, path));
        let names = listed(&names.collect::<Vec<_>>(), NAMED, "more");
        let beyond = format!(
            "Not compiled: {names}. No build of the project has what lies in no source directory, or the tests of a package."
        );
        let Checked {
            checked, unchecked, ..
        } = &verdict.built;
        match checked.is_empty() && unchecked.is_empty() && verdict.before.is_empty() {
            true => beyond,
            false => format!("{built} {beyond}"),
        }
    }

    /// An agent that hears of errors compiles again to look at them, so those that the change
    /// does not bring are told as such.
    fn describe_build(&self, verdict: &Verdict) -> String {
        let Checked {
            checked, unchecked, ..
        } = &verdict.built;
        let built = match checked.is_empty() {
            true => String::new(),
            false => format!(", built from {}", listed(checked, NAMED, "more")),
        };
        let compiles = format!("compiles with it{built}. There is no need to compile it again.");
        let Some(first) = verdict.before.first() else {
            return format!("The project {compiles}");
        };

        let root = &self.project.root;
        let errors = format!("{} error(s) from before this change", verdict.before.len());
        let first = format!(
            "the first in {}:{} ({})",
            name_from(root, &first.path),
            first.problem.range.start.line + 1,
            first.problem.title
        );
        // An error can keep the compiler from others in the same file
        let draft = self.draft();
        let is_changed = |path: &&PathBuf| draft.base_of(path) != draft.text_of(path);
        let own = verdict
            .before
            .iter()
            .map(|one| &one.path)
            .filter(is_changed);
        let own = grouped(own.map(|path| (name_from(root, path), ()))).into_iter();
        let own: Vec<String> = own.map(|(name, _)| name).collect();
        let unsure = match own.is_empty() {
            true => String::new(),
            false => format!(
                " There can be more to find in {}, which the change touches, once that is mended.",
                listed(&own, NAMED, "more")
            ),
        };
        if unchecked.is_empty() {
            return format!(
                "The project {compiles} It has {errors} in what nothing else imports, {first}.{unsure}"
            );
        }
        let rest = match checked.is_empty() {
            true => String::new(),
            false => format!(" The rest {compiles}"),
        };
        format!(
            "{} could not be checked, because what it imports has {errors}, {first}.{unsure}{rest}",
            listed(unchecked, NAMED, "more")
        )
    }

    /// The files of the draft are written. Of the errors that were `known` before, those are
    /// still there which the compiler found again, and those in files that it did not look
    /// at.
    pub(super) fn keep_errors(&self, known: Option<Errors>, verdict: &Verdict) -> Outcome<()> {
        let Some(known) = known else {
            return Ok(());
        };
        let reached = verdict.built.reached.iter().map(PathBuf::as_path);
        let reached: HashSet<&Path> = reached.collect();
        let left = known.iter().filter(|((uri, ..), _)| {
            let path = uri.as_ref().and_then(|uri| uri.to_file_path().ok());
            path.is_none_or(|path| !reached.contains(path.as_path()))
        });
        let left = left.flat_map(|(error, count)| repeat_n(error.clone(), *count));
        let again = verdict.before.iter().map(|one| one.problem.signature());
        let errors = Later::is(counted(left.chain(again)));
        self.project.has_errors(self.disk_state()?, errors);
        Ok(())
    }
}

/// An error for the agent, with the imports of which each has the name that is missing
fn with_imports(draft: &Draft, found: &Found) -> Problem {
    let DraftProblem { title, message, .. } = &found.problem;
    let missing = draft.missing.get(&found.path);
    let missing = missing.map_or(&[][..], |(_, missing)| missing);
    let named = missing.iter().filter(|one| {
        let is_known = !one.imports.is_empty();
        is_known && message.contains(&one.name)
    });
    let imports: String = named
        .map(|one| {
            format!(
                "\nImports that have {}: {}",
                one.name,
                one.imports.join(" | ")
            )
        })
        .collect();
    Problem {
        title: title.clone(),
        message: format!("{message}{imports}"),
    }
}
