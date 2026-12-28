//! Running the calls of tools, each when its turn has come

use serde_json::Value;
use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use crate::failure::{refused, Failure, Outcome};
use crate::files;
use crate::service::{Call, Service};
use crate::tools::shape::Arguments;
use crate::tools::work::Work;
use crate::turns::Turn;

/// How often a call computes its change, where somebody else writes to the same files
/// every time
const MOST_STARTS: usize = 3;

/// The Elm project that a call is about, by the draft that it works on or by the first of
/// its files that lies in one. `None` where it names none.
fn project_of(service: &Service, given: &Arguments) -> Option<PathBuf> {
    let draft = given.get("draft").and_then(Value::as_str);
    if let Some(root) = draft.and_then(|id| service.drafts.root_of(id)) {
        return Some(root);
    }
    let named = ["file_path", "new_path", "old_path"].map(|name| given.get(name));
    let edited = given
        .get("edits")
        .and_then(|edits| edits.get(0)?.get("file"));
    let mut paths = named.into_iter().chain([edited]).flatten();
    paths.find_map(|path| files::project_of(Path::new(path.as_str()?)))
}

/// Take a place for a call behind those for the same project. A call that names no
/// project runs at once.
pub(crate) fn line_up(service: &Service, reads: bool, given: &Arguments) -> Option<Turn> {
    let root = project_of(service, given)?;
    Some(service.line_up(&root, reads))
}

/// Run a call once its turn has come, and again where its change was for files that
/// somebody else wrote in the meantime. None is written then.
pub(crate) fn run_in_turn(
    service: &Service,
    call: &Call,
    turn: Option<Turn>,
    run: impl Fn(&Work) -> Outcome<String>,
) -> Outcome<String> {
    if let Some(turn) = &turn {
        turn.wait();
    }
    for start in 1.. {
        call.check()?;
        let work = Work::new(service, call);
        match catch_unwind(AssertUnwindSafe(|| run(&work))) {
            Ok(Err(Failure::FilesChanged(_))) if start < MOST_STARTS => {}
            Ok(said) => return said,
            Err(panic) => return refused(fault(panic.as_ref())),
        }
    }
    unreachable!("the last start returns")
}

/// What a call answers that stopped on a fault of the program. Its log says where.
fn fault(panic: &(dyn Any + Send)) -> String {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    let text = text.or_else(|| panic.downcast_ref::<&str>().copied());
    format!(
        "The call stopped on a fault of elm-lsp-rust: {}",
        text.unwrap_or("unknown")
    )
}

/// Whether a value of a call says yes, as true, "true" and 1 do
pub(crate) fn says_yes(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(it)) => *it,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Options;
    use std::cell::Cell;

    #[test]
    fn a_change_for_files_that_others_wrote_starts_over_three_times_at_most() {
        let (service, call) = (Service::new(Options::default()), Call::default());
        let starts = Cell::new(0);
        let start = |until: usize| {
            starts.set(0);
            run_in_turn(&service, &call, None, |_| {
                starts.set(starts.get() + 1);
                match starts.get() < until {
                    true => Err(Failure::FilesChanged("Others wrote".to_string())),
                    false => Ok("Done".to_string()),
                }
            })
        };
        assert_eq!((start(1), starts.get()), (Ok("Done".to_string()), 1));
        assert_eq!((start(3), starts.get()), (Ok("Done".to_string()), 3));
        let given_up = Err(Failure::FilesChanged("Others wrote".to_string()));
        assert_eq!((start(9), starts.get()), (given_up, 3));

        call.cancel();
        let said = run_in_turn(&service, &call, None, |_| panic!("It ran"));
        assert_eq!(
            said,
            refused("The call was cancelled, so no file was changed.")
        );
    }

    #[test]
    fn a_fault_of_a_tool_is_an_answer() {
        let (service, call) = (Service::new(Options::default()), Call::default());
        let said = run_in_turn(&service, &call, None, |_| panic!("No {}", "way"));
        assert_eq!(
            said,
            refused("The call stopped on a fault of elm-lsp-rust: No way")
        );
    }
}
