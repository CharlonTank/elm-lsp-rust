//! A hook of Claude Code that has the Elm code of a project changed by the tools of this
//! program alone, for a server that runs with --ask: those write nothing that does not
//! compile. README.md says how to register it.

use serde_json::{json, Value};
use std::ffi::OsStr;
use std::path::Path;

use crate::files;

const REASON: &str = "Elm code of this project is changed by the elm_* tools, which write nothing that does not compile. \
     elm_change takes {\"file\", \"old\", \"new\"} for a piece of code, and {\"file\", \"source\"} for whole declarations and for a new file. \
     elm_rename, elm_add_variant, elm_add_field and the others change what the whole project uses. \
     If no such tool is there, say so and stop: the server is not connected.";

/// Whether only the tools change a file. One outside of any Elm project, of which the
/// server knows nothing, and the migrations and frozen types of a Lamdera app stay open
/// to any other.
fn is_ours(path: &Path) -> bool {
    let is_elm = path.extension() == Some(OsStr::new("elm"));
    is_elm && !files::is_evergreen(path) && files::project_of(path).is_some()
}

/// What the hook says to a call of another tool, which it is given as JSON: that the call is
/// refused, or nothing where it can go on
pub(crate) fn answer(call: &str) -> Result<String, String> {
    let call = serde_json::from_str::<Value>(call);
    let call = call.map_err(|error| format!("The call of a tool is given as JSON: {error}"))?;
    let given = call["tool_input"]["file_path"].as_str();
    let from = Path::new(call["cwd"].as_str().unwrap_or("."));
    if !given.is_some_and(|given| is_ours(&from.join(given))) {
        return Ok(String::new());
    }
    let refused = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": REASON,
        }
    });
    Ok(refused.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn an_elm_file_of_a_project_is_changed_by_no_other_tool() {
        let (project, elsewhere) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        fs::write(project.path().join("elm.json"), "{}").unwrap();
        let answer_to = |input: Value| {
            let call = json!({ "cwd": project.path(), "tool_name": "Edit", "tool_input": input });
            answer(&call.to_string()).unwrap()
        };
        let edit = |path: &Path| answer_to(json!({ "file_path": path, "old_string": "a" }));

        // Neither the file nor its directory has to be there, and the session can name it
        // from its own directory
        let own = |path: &str| project.path().join(path);
        for file in [
            own("src/Main.elm"),
            own("src/Page/New.elm"),
            "src/Main.elm".into(),
        ] {
            let said: Value = serde_json::from_str(&edit(&file)).unwrap();
            let said = &said["hookSpecificOutput"];
            assert_eq!(said["hookEventName"], "PreToolUse");
            assert_eq!(said["permissionDecision"], "deny");
            assert_eq!(said["permissionDecisionReason"], REASON);
        }

        assert_eq!(edit(&own("elm.json")), "");
        assert_eq!(edit(&own("src/Evergreen/Migrate/V2.elm")), "");
        assert_eq!(edit(&elsewhere.path().join("Sketch.elm")), "");
        assert_eq!(answer_to(json!({ "command": "ls src/Main.elm" })), "");
        assert!(answer("Edit").is_err());
    }
}
