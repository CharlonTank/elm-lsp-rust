//! An application of a few dozen modules goes through the changes that an agent makes in one,
//! and back. It compiles after each of them, and in the end it is what it was.

use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Once;

use crate::support::{assert_has, assert_holds, frugal, run, Client, Dir, Ran};

/// The application, with a client of its own
struct App {
    project: Dir,
    client: Client,
    before: BTreeMap<String, String>,
}

impl App {
    fn new() -> Self {
        static PACKAGES: Once = Once::new();
        let project = Dir::copy_of("meetdown", "meetdown");
        let app = Self {
            client: Client::of(project.root()),
            before: project.sources(),
            project,
        };
        // Compilers that fetch the packages at the same time get into each other's way
        PACKAGES.call_once(|| drop(app.build()));
        app
    }

    /// Call a tool on a module, which does what it is asked for
    #[track_caller]
    fn call(&self, tool: &str, module: &str, mut arguments: Value) -> String {
        let file = self.project.path(&format!("src/{module}.elm"));
        arguments["file"] = file.into();
        self.client.call(tool, arguments).done()
    }

    /// How often an expression is in the modules, but for the snapshots of released versions
    fn count(&self, expression: &str) -> usize {
        let expression = Regex::new(&format!("(?m){expression}")).unwrap();
        let sources = self.project.sources().into_iter();
        let own = sources.filter(|(path, _)| !path.starts_with("src/Evergreen/"));
        own.map(|(_, text)| expression.find_iter(&text).count())
            .sum()
    }

    fn build(&self) -> Ran {
        let mut lamdera = frugal("lamdera");
        let entries = ["src/Backend.elm", "src/Frontend.elm"];
        let make = lamdera.arg("make").args(entries).arg("--output=/dev/null");
        run(make.current_dir(self.project.root()))
    }

    #[track_caller]
    fn assert_builds(&self, after: &str) {
        let ran = self.build();
        assert_eq!(ran.code, 0, "{after}: {}{}", ran.stdout, ran.stderr);
    }

    #[track_caller]
    fn assert_as_before(&self, after: &str) {
        let now = self.project.sources();
        let names = |files: &BTreeMap<String, String>| files.keys().cloned().collect::<Vec<_>>();
        assert_eq!(names(&now), names(&self.before), "{after}");
        for (path, text) in &self.before {
            assert_eq!(&now[path], text, "{path} after {after}");
        }
    }

    /// Put back what was there, for a change that has no way back
    fn restore(&self) {
        for (path, text) in &self.before {
            if self.project.read(path) != *text {
                self.project.write(path, text);
            }
        }
    }

    /// Give something another name in so many places, and then its own again. The type is
    /// that of a field.
    #[track_caller]
    fn rename_and_back(&self, place: (&str, &str), old: &str, new: &str, places: usize) {
        let (module, kind) = place;
        let (kind, of) = kind.split_once(" of ").unwrap_or((kind, ""));
        let rename = |from: &str, to: &str| {
            let names = json!({ "old_name": from, "new_name": to, "kind": kind, "type": of });
            self.call("elm_rename", module, names)
        };
        let word = |name: &str| self.count(&format!(r"\b{name}\b"));
        let (of_old, of_new) = (word(old), word(new));
        let said = rename(old, new);
        assert_eq!(word(new) - of_new, places, "{said}");
        assert_eq!(of_old - word(old), places, "{said}");
        self.assert_builds(&format!("{old} was renamed to {new}"));
        rename(new, old);
        self.assert_as_before(&format!("{new} was renamed to {old}"));
    }

    /// Take a file to another place or name, and back. All that import its module follow.
    #[track_caller]
    fn take_and_back(&self, from: &str, to: &str) {
        let take = |from: &str, to: &str| match from.contains('/') || to.contains('/') {
            true => {
                let target = json!({ "target_path": format!("src/{to}.elm") });
                self.call("elm_move_file", from, target)
            }
            false => {
                let name = json!({ "new_name": format!("{to}.elm") });
                self.call("elm_rename_file", from, name)
            }
        };
        let importers = |path: &str| {
            let module = path.replace('/', r"\.");
            self.count(&format!(r"^import {module}(?: |$)"))
        };
        let expected = importers(from);
        assert!(expected > 0, "nothing imports {from}");
        take(from, to);
        assert_eq!((importers(from), importers(to)), (0, expected), "{to}");
        assert!(!self.project.has(&format!("src/{from}.elm")));
        let text = self.project.read(&format!("src/{to}.elm"));
        let module = to.replace('/', ".");
        assert_has(&text, &format!(r"\A(?:port )?module {module} exposing"));
        self.assert_builds(&format!("{from} went to {to}"));
        take(to, from);
        self.assert_as_before(&format!("{to} went to {from}"));
    }
}

#[test]
fn functions_have_another_name_and_their_own_again() {
    let app = App::new();
    app.rename_and_back(("Event", "function"), "newEvent", "createEvent", 4);
    app.rename_and_back(("Description", "function"), "toString", "display", 13);
    // The module has parameters called groupName
    app.rename_and_back(("Group", "function"), "name", "getGroupName", 18);
    app.rename_and_back(("Route", "function"), "encode", "encodeRoute", 40);
    let (old, new) = ("cryptoHashToString", "idToString");
    app.rename_and_back(("Id", "function"), old, new, 8);
}

#[test]
fn types_have_another_name_and_their_own_again() {
    let app = App::new();
    app.rename_and_back(("FrontendUser", "type"), "FrontendUser", "AppUser", 23);
    app.rename_and_back(("GroupPage", "type"), "Model", "PageModel", 25);
    // The variant of this type has its name, and keeps it
    app.rename_and_back(("Group", "type"), "EventId", "GroupEventId", 70);
    app.rename_and_back(("Types", "type"), "LoginStatus", "UserLoginStatus", 3);
    app.rename_and_back(("Route", "type"), "Route", "AppRoute", 33);
}

#[test]
fn variants_have_another_name_and_their_own_again() {
    let app = App::new();
    let (old, new) = ("LoginStatusPending", "PendingLoginStatus");
    app.rename_and_back(("Types", "variant"), old, new, 28);
    app.rename_and_back(("Group", "variant"), "UnlistedGroup", "HiddenGroup", 6);
    app.rename_and_back(("Types", "variant"), "English", "LanguageEnglish", 8);
    app.rename_and_back(("Types", "variant"), "LightTheme", "DayTheme", 8);
    app.rename_and_back(("AdminStatus", "variant"), "IsNotAdmin", "NotAnAdmin", 12);
}

#[test]
fn fields_have_another_name_and_their_own_again() {
    let app = App::new();
    // More than ten other types have a field called name or description
    let user = ("FrontendUser", "field of FrontendUser");
    app.rename_and_back(user, "name", "userName", 10);
    app.rename_and_back(user, "description", "bio", 5);
    app.rename_and_back(("Types", "field of LoginForm"), "email", "userEmail", 7);
    // The variant of the type holds the record. Other modules call the functions
    // Group.ownerId and Group.visibility, which read the fields.
    let group = ("Group", "field of Group");
    app.rename_and_back(group, "ownerId", "creatorId", 3);
    app.rename_and_back(group, "visibility", "groupVisibility", 4);
}

#[test]
fn modules_have_another_name_and_their_own_again() {
    let app = App::new();
    app.take_and_back("HtmlId", "DomId");
    app.take_and_back("Link", "WebLink");
    app.take_and_back("Id", "Identifier");
    app.take_and_back("Route", "AppRoute");
    app.take_and_back("Event", "CalendarEvent");
    app.take_and_back("Name", "UserName");
}

#[test]
fn modules_go_to_a_directory_and_back() {
    let app = App::new();
    app.take_and_back("Cache", "Utils/Cache");
    app.take_and_back("Privacy", "Types/Privacy");
    app.take_and_back("Id", "Types/Id");
    app.take_and_back("Route", "Navigation/Route");
    app.take_and_back("Group", "Models/Group");
}

#[test]
fn modules_go_to_a_directory_of_a_directory_and_back() {
    let app = App::new();
    app.take_and_back("Event", "Domain/Events/Event");
    app.take_and_back("FrontendUser", "Users/FrontendUser");
    app.take_and_back("Description", "Core/Description");
    app.take_and_back("LoginForm", "Auth/LoginForm");
    app.take_and_back("AdminStatus", "Admin/Status/AdminStatus");
}

#[test]
fn a_module_has_to_be_in_an_elm_file() {
    let app = App::new();
    let file = app.project.path("src/Env.elm");
    let name = json!({ "file": file, "new_name": "Invalid.txt" });
    let refused = app.client.call("elm_rename_file", name).refused();
    assert_holds(&refused, ".elm");
    let target = json!({ "file": file, "target_path": "src/Invalid.txt" });
    let refused = app.client.call("elm_move_file", target).refused();
    assert_holds(&refused, ".elm");
    app.assert_as_before("two refusals");
}

#[test]
fn a_function_moves_where_no_module_would_import_itself() {
    let app = App::new();
    let moved = |name: &str, from: &str, to: &str| {
        let arguments = json!({
            "file": app.project.path(&format!("src/{from}.elm")),
            "name": name,
            "target": app.project.path(&format!("src/{to}.elm")),
        });
        app.client.call("elm_move_function", arguments)
    };
    for (name, from, to) in [
        ("errorToString", "Description", "Group"),
        ("toString", "EventName", "Event"),
        ("namesMatch", "GroupName", "Group"),
    ] {
        moved(name, from, to).done();
        app.assert_builds(&format!("{name} went to {to}"));
        app.restore();
    }
    assert_holds(
        &moved("toString", "Name", "FrontendUser").refused(),
        "it would close an import cycle: Route would import FrontendUser, which imports ProfileImage, which imports Ui, which imports Route. No file was changed",
    );
    assert_holds(
        &moved("decode", "Route", "Types").refused(),
        "decodeToken uses deleteUserTokenName, eventIdName, groupIdName, loginTokenName, which Route does not expose",
    );
    app.assert_as_before("two refusals");
}

#[test]
fn a_variant_goes_with_its_branches_and_leaves_a_debug_todo_for_each_value() {
    let app = App::new();
    // Each with its values, with the branches that name it, and with what else has the name:
    // a comment, or a variant of another type
    for (module, name, values, branches, others) in [
        ("AdminStatus", "IsNotAdmin", 4, 7, 0),
        ("Event", "EventCancelled", 1, 4, 0),
        ("EventName", "EventNameTooLong", 1, 1, 0),
        ("Group", "PublicGroup", 6, 3, 1),
        ("Route", "AdminRoute", 3, 3, 0),
        ("Types", "LoggedIn", 2, 30, 0),
        ("Types", "LoginStatusPending", 1, 25, 0),
        ("Event", "MeetOnlineAndInPerson", 2, 20, 11),
    ] {
        let of = json!({ "name": name });
        let told = app.call("elm_prepare_remove_variant", module, of.clone());
        let numbers = format!(
            "\nConstructor usages (replaced with Debug.todo): {values}\nPattern usages (auto-removable): {branches}\nCan remove: Yes\n"
        );
        assert_holds(&told, &numbers);

        let said = app.call("elm_remove_variant", module, of);
        let done = format!("Successfully: Removed variant '{name}', replaced {values} constructor usage(s) with Debug.todo, removed {branches} pattern match branch(es)");
        assert_holds(&said, &done);
        let todo = format!(r#"\(Debug\.todo "FIXME: Variant Removal: {name}"\)"#);
        assert_eq!(app.count(&todo), values, "{said}");
        let named = app.count(&format!(r"\b{name}\b"));
        assert_eq!(named, values + others, "{said}");
        app.assert_builds(&format!("{name} was removed"));
        app.restore();
    }
}

#[test]
fn a_large_module_is_looked_up_and_compiled() {
    let app = App::new();
    let page = app.project.read("src/GroupPage.elm");
    let place = |expression: &str| {
        let found = Regex::new(expression).unwrap().captures(&page).unwrap();
        let at = found.get(1).unwrap().start();
        let line = page[..at].matches('\n').count();
        json!({ "line": line, "character": at - page[..at].rfind('\n').unwrap() - 1 })
    };
    let user = place(r"(?m)^\w+ :.* (FrontendUser)\b");
    let found = app.call("elm_definition", "GroupPage", user);
    let declared = app.project.path("src/FrontendUser.elm");
    assert_eq!(found, format!("Definition at {declared}:8:11"));

    let symbols = app.call("elm_symbols", "GroupPage", json!({ "limit": 500 }));
    assert_has(&symbols, r"(?m)^update \(function\) at line \d+$");
    assert_has(&symbols, r"(?m)^Msg \(type\) at line \d+$");
    let symbols = app.call("elm_symbols", "Types", json!({ "limit": 500 }));
    assert_has(&symbols, r"(?m)^FrontendModel \(type\) at line \d+$");

    for module in ["Route", "Frontend"] {
        let said = app.call("elm_diagnostics", module, json!({}));
        assert_eq!(said, "No errors or warnings", "{module}");
    }
}
