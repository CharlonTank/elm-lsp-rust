//! Which tool a call of a client means, and with which arguments. A client calls the
//! tools that it was told of, or any other by its whole name, and it can name an
//! argument in several ways.

use serde_json::{json, Value};

use super::definitions::{HELP, HELP_READ_ONLY};
use crate::calls::says_yes;
use crate::tools::shape::Arguments;
use crate::tools::Tool;

/// How a client can name an argument of a tool, the best first
const ALIASES: [(&str, &[&str]); 19] = [
    ("file_path", &["file_path", "file", "path"]),
    ("character", &["character", "char", "col"]),
    ("start_line", &["start_line", "line"]),
    ("start_char", &["start_char", "character", "char", "col"]),
    ("action_title", &["action_title", "apply", "title"]),
    ("old_name", &["old_name", "name", "old"]),
    ("newName", &["newName", "new_name", "new"]),
    ("new_name", &["new_name", "newName", "new"]),
    ("function_name", &["function_name", "name"]),
    ("target_module", &["target_module", "target"]),
    ("target_path", &["target_path", "target"]),
    ("old_path", &["old_path", "file", "file_path"]),
    ("new_path", &["new_path", "target", "target_path"]),
    ("type_name", &["type_name", "type", "name"]),
    (
        "new_variant_name",
        &["new_variant_name", "variant", "new_name"],
    ),
    ("variant_args", &["variant_args", "args"]),
    ("variant_name", &["variant_name", "name"]),
    ("field_name", &["field_name", "name"]),
    ("names", &["names", "name"]),
];

/// The tools that a client is told of and that are an action each
const DIRECT: [&str; 5] = [
    "elm_rename",
    "elm_move_function",
    "elm_add_variant",
    "elm_remove_variant",
    "elm_remove_field",
];

/// The tools that take the name of an action. The last one had all of them once.
const BY_ACTION: [&str; 3] = ["elm_query", "elm_edit", "elm"];

pub(super) enum Meaning<'t, T> {
    Help(String),
    Tool {
        tool: &'t T,
        /// What the client called it
        action: String,
        /// Its arguments by the names that the client gave them
        given: Arguments,
    },
}

/// The action that another name stands for, with what that name says beside it
fn known_as(action: &str) -> Option<(&'static str, Option<(&'static str, Value)>)> {
    let kind = |kind: &str| Some(("rename", Some(("kind", json!(kind)))));
    let dry_run = |action: &'static str| Some((action, Some(("dry_run", json!(true)))));
    match action {
        "rename_variant" => kind("variant"),
        "rename_type" => kind("type"),
        "rename_function" => kind("function"),
        "rename_field" => kind("field"),
        "prepare_add_variant" => dry_run("add_variant"),
        "prepare_remove_variant" => dry_run("remove_variant"),
        "prepare_remove_field" => dry_run("remove_field"),
        "apply_code_action" => Some(("code_actions", Some((APPLIES, json!(true))))),
        "generate_erd" => Some(("erd", None)),
        _ => None,
    }
}

/// What tells that a code action is to be applied where its title is missing
const APPLIES: &str = "_requireApply";

fn all_actions() -> String {
    let names = HELP.map(|(name, _)| name);
    names.join(", ")
}

/// The name of the tool for an action
fn tool_for(action: &str, given: &Arguments) -> Result<String, String> {
    let has = |name: &str| given.get(name).is_some_and(|value| !value.is_null());
    Ok(match action {
        "definition"
        | "references"
        | "symbols"
        | "diagnostics"
        | "format"
        | "move_function"
        | "rename_file"
        | "move_file"
        | "notify_file_changed" => format!("elm_{action}"),
        "add_variant" | "remove_variant" | "remove_field" => {
            let is_dry = says_yes(given.get("dry_run")) || says_yes(given.get("prepare"));
            let prepare = if is_dry { "prepare_" } else { "" };
            format!("elm_{prepare}{action}")
        }
        "code_actions" => {
            let applies = says_yes(given.get(APPLIES))
                || ["apply", "action_title", "title"]
                    .iter()
                    .any(|name| has(name));
            let apply = if applies {
                "elm_apply_code_action"
            } else {
                "elm_code_actions"
            };
            apply.to_string()
        }
        "rename" => match given.get("kind") {
            None => "elm_rename".to_string(),
            Some(Value::String(kind))
                if ["variant", "type", "function", "field"].contains(&kind.as_str()) =>
            {
                format!("elm_rename_{kind}")
            }
            Some(kind) => {
                let kind = kind.as_str().map_or(kind.to_string(), str::to_string);
                return Err(format!(
                    "Invalid rename kind \"{kind}\". Use variant|type|function|field"
                ));
            }
        },
        "erd" => "elm_generate_erd".to_string(),
        _ => {
            return Err(format!(
                "Unknown action \"{action}\". Valid: {}, help",
                all_actions()
            ))
        }
    })
}

/// What a call of the tool `name` means. `named` finds the tools by their whole names.
pub(super) fn meaning_of<'t, T>(
    name: &str,
    given: Option<&Value>,
    reads_only: bool,
    named: impl Fn(&str) -> Option<&'t T>,
) -> Result<Meaning<'t, T>, String> {
    let object = given.and_then(Value::as_object);
    let (action, mut given) = if DIRECT.contains(&name) {
        let given = object.ok_or_else(|| format!("Arguments for '{name}' must be an object"))?;
        (name.to_string(), given.clone())
    } else if BY_ACTION.contains(&name) {
        let given = object.ok_or("Arguments must be an object with an 'action' string")?;
        let mut given = given.clone();
        let action = given.remove("action");
        let action = action.as_ref().and_then(Value::as_str).map(str::trim);
        let Some(action) = action.filter(|action| !action.is_empty()) else {
            return Err(format!("Missing 'action'. Valid: {}, help", all_actions()));
        };
        if let Some(Value::Object(params)) = given.remove("params") {
            given.extend(params);
        }
        (action.to_string(), given)
    } else {
        // Each tool can be called by its name, so that a session goes on that was told of
        // all of them by an older server
        let tool = named(name).ok_or_else(|| format!("Tool {name} not found."))?;
        let given = object.ok_or_else(|| format!("Arguments for '{name}' must be an object"))?;
        return Ok(Meaning::Tool {
            tool,
            action: name.to_string(),
            given: given.clone(),
        });
    };

    let plain = action.strip_prefix("elm_").unwrap_or(&action);
    let (known, along) = known_as(plain).unwrap_or((plain, None));
    if let Some((name, value)) = along {
        given.entry(name).or_insert(value);
    }
    if known == "help" {
        return help(&given, reads_only).map(Meaning::Help);
    }
    let tool = tool_for(known, &given)?;
    let tool = named(&tool).ok_or_else(|| format!("Tool {tool} not found."))?;
    let action = action
        .strip_prefix("elm_")
        .filter(|_| DIRECT.contains(&name))
        .unwrap_or(&action)
        .to_string();
    Ok(Meaning::Tool {
        tool,
        action,
        given,
    })
}

/// How one action is called, or all of them
fn help(given: &Arguments, reads_only: bool) -> Result<String, String> {
    let is_offered = |name: &str| !reads_only || HELP_READ_ONLY.contains(&name);
    let offered = || HELP.iter().filter(|(name, _)| is_offered(name));
    let about = ["action", "name", "topic"]
        .iter()
        .find_map(|name| given.get(*name)?.as_str());
    let Some(about) = about.filter(|about| !about.is_empty()) else {
        let texts: Vec<&str> = offered().map(|(_, text)| *text).collect();
        return Ok(texts.join("\n"));
    };
    let about = about.strip_prefix("elm_").unwrap_or(about);
    let known = known_as(about).map_or(about, |(action, _)| action);
    match offered().find(|(name, _)| *name == known) {
        Some((_, text)) => Ok(text.to_string()),
        None => {
            let names: Vec<&str> = offered().map(|(name, _)| *name).collect();
            Err(format!(
                "Unknown action \"{about}\". Valid: {}",
                names.join(", ")
            ))
        }
    }
}

/// The arguments of a tool by its own names for them, from those that a client gave
pub(super) fn arguments_of(tool: &Tool, given: &Arguments) -> Arguments {
    let named = tool.input.iter().filter_map(|field| {
        let known = ALIASES.iter().find(|(name, _)| *name == field.name);
        let own = [field.name];
        let mut names = known.map_or(own.as_slice(), |(_, names)| names).iter();
        let value = names.find_map(|name| given.get(*name))?;
        Some((field.name.to_string(), value.clone()))
    });
    let mut arguments: Arguments = named.collect();
    if ["elm_code_actions", "elm_apply_code_action"].contains(&tool.name) {
        for (end, start) in [("end_line", "start_line"), ("end_char", "start_char")] {
            if let (None, Some(start)) = (arguments.get(end), arguments.get(start).cloned()) {
                arguments.insert(end.to_string(), start);
            }
        }
    }
    let is_empty = |value: &Value| value.as_array().is_some_and(Vec::is_empty);
    if tool.name == "elm_add_variant" && arguments.get("branches").is_some_and(is_empty) {
        arguments.remove("branches");
    }
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools;

    /// The name of the tool that is meant and its arguments, or what the client is told
    fn meant(name: &str, given: Value) -> Result<(String, Value), String> {
        let mut all = tools::all();
        all.push(tools::rename());
        let named = |name: &str| all.iter().find(|tool| tool.name == name);
        Ok(match meaning_of(name, Some(&given), false, named)? {
            Meaning::Help(text) => ("help".to_string(), json!(text)),
            Meaning::Tool { tool, given, .. } => (
                tool.name.to_string(),
                Value::Object(arguments_of(tool, &given)),
            ),
        })
    }

    #[test]
    fn a_call_means_a_tool_and_its_arguments_by_any_of_their_names() {
        for (name, given, tool, arguments) in [
            (
                "elm_rename",
                json!({ "file": "A.elm", "old_name": "a", "new_name": "b" }),
                "elm_rename",
                json!({ "file_path": "A.elm", "old_name": "a", "newName": "b" }),
            ),
            (
                "elm_rename",
                json!({ "file": "A.elm", "old": "a", "new": "b", "kind": "field", "line": 3 }),
                "elm_rename_field",
                json!({ "file_path": "A.elm", "old_name": "a", "newName": "b", "line": 3 }),
            ),
            (
                "elm_query",
                json!({ "action": "definition", "params": { "file": "A.elm", "line": 1, "char": 2 } }),
                "elm_definition",
                json!({ "file_path": "A.elm", "line": 1, "character": 2 }),
            ),
            (
                "elm_query",
                json!({ "action": " elm_prepare_remove_field ", "file": "A.elm", "name": "f" }),
                "elm_prepare_remove_field",
                json!({ "file_path": "A.elm", "field_name": "f" }),
            ),
            (
                "elm_edit",
                json!({ "action": "code_actions", "params": { "path": "A.elm", "line": 1, "char": 2, "apply": "Fix" } }),
                "elm_apply_code_action",
                json!({ "file_path": "A.elm", "start_line": 1, "start_char": 2, "end_line": 1, "end_char": 2, "action_title": "Fix" }),
            ),
            (
                "elm_add_variant",
                json!({ "file": "A.elm", "type": "T", "variant": "V", "branches": [] }),
                "elm_add_variant",
                json!({ "file_path": "A.elm", "type_name": "T", "new_variant_name": "V" }),
            ),
            (
                "elm_add_variant",
                json!({ "file": "A.elm", "type": "T", "variant": "V", "dry_run": true }),
                "elm_prepare_add_variant",
                json!({ "file_path": "A.elm", "type_name": "T", "new_variant_name": "V" }),
            ),
            (
                "elm_symbols",
                json!({ "file_path": "A.elm" }),
                "elm_symbols",
                json!({ "file_path": "A.elm" }),
            ),
        ] {
            assert_eq!(
                meant(name, given),
                Ok((tool.to_string(), arguments)),
                "{name}"
            );
        }
    }

    #[test]
    fn a_call_that_means_nothing_says_what_there_is() {
        for (name, given, reason) in [
            (
                "elm_rename",
                json!("a"),
                "Arguments for 'elm_rename' must be an object",
            ),
            (
                "elm_query",
                json!([]),
                "Arguments must be an object with an 'action' string",
            ),
            ("elm_nothing", json!({}), "Tool elm_nothing not found."),
            (
                "elm_rename",
                json!({ "kind": "module" }),
                "Invalid rename kind \"module\". Use variant|type|function|field",
            ),
        ] {
            assert_eq!(meant(name, given), Err(reason.to_string()));
        }
        let missing = meant("elm_query", json!({ "action": " " })).unwrap_err();
        assert!(missing.starts_with("Missing 'action'. Valid: definition, references,"));
        let unknown = meant("elm_edit", json!({ "action": "fly" })).unwrap_err();
        assert!(unknown.starts_with("Unknown action \"fly\". Valid: definition,"));
    }

    #[test]
    fn help_is_about_one_action_or_about_all() {
        let (_, all) = meant("elm_query", json!({ "action": "help" })).unwrap();
        assert_eq!(all.as_str().unwrap().lines().count(), HELP.len());
        let about = json!({ "action": "help", "params": { "action": "elm_rename_type" } });
        let (_, one) = meant("elm_query", about).unwrap();
        assert!(one.as_str().unwrap().starts_with("elm_rename("));
        let given = json!({ "topic": "format" }).as_object().unwrap().clone();
        assert!(help(&given, true)
            .unwrap_err()
            .starts_with("Unknown action \"format\". Valid: definition,"));
    }
}
