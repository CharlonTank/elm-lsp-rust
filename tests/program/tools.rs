//! Refactorings of the projects in tests/fixture and tests/fixture-fields, called as a
//! harness calls them and checked with the Elm compiler

use serde_json::{json, Value};
use std::fs;
use std::path::Path;

use crate::asking::with;
use crate::support::{assert_has, assert_holds, assert_lacks, elm_make, Client, Dir, REPO};

/// What a tool did to a fresh copy of a project
struct Called {
    project: Dir,
    /// Where the project is copied from, below tests/
    fixture: String,
    /// The file that the tool was called on, below src/ as all others here
    file: String,
    answer: String,
}

impl Called {
    /// Call a tool on a file of a project
    fn on(fixture: &str, tool: &str, file: &str, arguments: Value) -> Self {
        Self::after(|_| (), fixture, tool, file, arguments)
    }

    /// The same once the copy has been changed
    fn after(
        change: impl FnOnce(&Dir),
        fixture: &str,
        tool: &str,
        file: &str,
        arguments: Value,
    ) -> Self {
        let project = Dir::copy_of(fixture, "project");
        change(&project);
        let client = Client::of(project.root());
        let place = json!({ "file_path": project.path(&format!("src/{file}")) });
        let answer = client.call(tool, with(place, arguments)).text;
        Self {
            project,
            fixture: fixture.to_string(),
            file: file.to_string(),
            answer,
        }
    }

    fn on_fields(fixture: &str, tool: &str, file: &str, arguments: Value) -> Self {
        Self::on(&format!("fixture-fields/{fixture}"), tool, file, arguments)
    }

    #[track_caller]
    fn read(&self, file: &str) -> String {
        self.project.read(&format!("src/{file}"))
    }

    fn original(&self, file: &str) -> String {
        let source = Path::new(REPO).join("tests").join(&self.fixture);
        fs::read_to_string(source.join("src").join(file)).unwrap()
    }

    #[track_caller]
    fn assert_unchanged(&self, file: &str) {
        assert_eq!(self.read(file), self.original(file));
    }

    /// Check that the project compiles, with the file that the tool was called on
    #[track_caller]
    fn assert_builds(&self) {
        let mut files = vec!["src/Main.elm".to_string(), format!("src/{}", self.file)];
        files.dedup();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let ran = elm_make(self.project.root(), &files);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
    }
}

/// The place of a name, which counts its lines as an editor does
fn at(line: u32, character: u32) -> Value {
    json!({ "line": line - 1, "character": character })
}

fn rename_field(fixture: &str, file: &str, place: Value, names: [&str; 2]) -> Called {
    let [old, new] = names;
    let names = json!({ "old_name": old, "newName": new });
    Called::on_fields(fixture, "elm_rename_field", file, with(place, names))
}

fn remove_field(fixture: &str, file: &str, place: Value, name: &str) -> Called {
    let field = with(place, json!({ "field_name": name }));
    Called::on_fields(fixture, "elm_remove_field", file, field)
}

#[test]
fn a_field_is_renamed_in_an_access_and_an_update_and_not_in_another_alias() {
    let names = json!({ "old_name": "name", "newName": "userName" });
    let (tool, file) = ("elm_rename_field", "FieldRename.elm");
    let called = Called::on("fixture", tool, file, with(at(5, 6), names));
    let text = called.read(file);
    for one in [
        "{ userName : String\n    , email",
        "person.userName",
        "{ person | userName = newName }",
        "visitor.name",
    ] {
        assert_holds(&text, one);
    }
    called.assert_builds();
}

#[test]
fn a_field_is_renamed_where_no_annotation_names_the_type_of_its_record() {
    let names = ["title", "heading"];
    let called = rename_field("unannotated-uses", "Account.elm", at(5, 6), names);
    assert_holds(&called.answer, "2 files (10 total edits)");
    // In chained access, case, let, lambda, accessor and lambda pattern
    let text = called.read("Main.elm");
    for one in [
        "login.account.heading",
        "List.map .heading accounts",
        r"\{ heading } -> heading",
        r#"{ heading = "Savings""#,
    ] {
        assert_holds(&text, one);
    }
    called.assert_builds();
}

#[test]
fn an_alias_of_the_same_name_elsewhere_changes_nothing_on_every_call() {
    // The answer once depended on the order of a hash map, which differs from one call to
    // the next
    for _ in 0..5 {
        let names = ["title", "heading"];
        let called = rename_field("namesake-alias", "Item.elm", at(5, 6), names);
        assert_holds(&called.answer, "2 files (5 total edits)");
        called.assert_builds();
    }
}

#[test]
fn an_update_of_another_record_in_a_case_branch_stays() {
    let names = ["title", "heading"];
    let called = rename_field("other-record-in-lambda", "Tile.elm", at(5, 6), names);
    assert_holds(&called.answer, "2 files (3 total edits)");
    called.assert_unchanged("Draft.elm");
    called.assert_builds();
}

#[test]
fn a_record_pattern_on_a_record_type_without_an_alias_stays() {
    let names = ["action", "verb"];
    let called = rename_field("inline-record-pattern", "Notice.elm", at(6, 6), names);
    assert_holds(&called.answer, "2 files (3 total edits)");
    assert_holds(
        &called.read("Notice.elm"),
        "fromPayload { title, action } =",
    );
    called.assert_builds();
}

#[test]
fn a_rename_is_refused_where_records_of_two_aliases_meet_in_one_function() {
    let names = ["title", "heading"];
    let called = rename_field("shared-record", "Tile.elm", at(5, 6), names);
    assert_holds(&called.answer, "not possible");
    assert_holds(&called.answer, "Draft.Draft");
    for file in ["Tile.elm", "Draft.elm", "Main.elm"] {
        called.assert_unchanged(file);
    }
}

#[test]
fn the_references_of_a_field_are_the_places_that_its_rename_changes() {
    let references = |fixture: &str, file: &str, place: Value| {
        Called::on_fields(fixture, "elm_references", file, place).answer
    };
    // The rename above changes ten places
    let of_declaration = references("unannotated-uses", "Account.elm", at(5, 6));
    assert_holds(&of_declaration, "Found 10 references");
    let of_accessor = references("unannotated-uses", "Main.elm", at(34, 14));
    assert_holds(&of_accessor, "Found 10 references");
    // Another alias's field of the same name is no reference, two records that values pass
    // through are
    let of_other = references("remove-field", "Other.elm", at(5, 6));
    assert_holds(&of_other, "Found 5 references");
    let of_shared = references("shared-record", "Tile.elm", at(5, 6));
    assert_holds(&of_shared, "Draft.elm");
}

#[test]
fn the_first_field_of_an_alias_is_removed_and_the_only_one_of_an_update() {
    let name = with(at(5, 6), json!({ "field_name": "name" }));
    let (tool, file) = ("elm_remove_field", "FieldRename.elm");
    let called = Called::on("fixture", tool, file, name);
    let text = called.read(file);
    for left in [
        "type alias Person =\n    { email : String\n    }",
        "Debug.todo",
        "updatePerson person newName =\n    person\n",
    ] {
        assert_holds(&text, left);
    }
    called.assert_builds();
}

#[test]
fn a_field_is_removed_from_every_shape_of_use_and_that_of_another_alias_stays() {
    let called = remove_field("remove-field", "Account.elm", at(5, 6), "title");
    assert_holds(&called.answer, "Successfully");
    // Written on one line and one per line
    let text = called.read("Main.elm");
    for removed in [
        "twoFields { owner } =",
        r"List.map (\_ -> (Debug.todo",
        r"List.map (\_ -> Debug.todo",
        "retitled account =\n    account\n",
        "{ account | rank = 1 }",
        "titleOf : a -> String",
        "inline : { owner : String, rank : Int } -> Account",
        "{ owner = \"Ada\"\n    , rank = 2",
        r#"other.title ++ Other.describe { title = "o", size = 1 }"#,
        r#"otherTitle { title = "", size = 0 }"#,
    ] {
        assert_holds(&text, removed);
    }
    called.assert_unchanged("Other.elm");
    assert_holds(&called.read("Account.elm"), r#"{ owner = "", rank = 0 }"#);
    called.assert_builds();
}

#[test]
fn a_call_of_the_constructor_loses_the_argument_of_the_removed_field() {
    let called = remove_field("remove-field-constructor", "Account.elm", at(5, 6), "title");
    assert_holds(&called.answer, "Successfully");
    assert_holds(&called.answer, "1 use(s) of the Account constructor");
    assert_holds(&called.read("Main.elm"), r#"Account.Account "Ada""#);
    called.assert_builds();
}

#[test]
fn a_removal_is_refused_where_records_meet_or_a_type_variable_is_left_unused() {
    for (fixture, file, line, name, reason) in [
        ("shared-record", "Tile.elm", 5, "title", "Draft.Draft"),
        (
            "remove-field-type-variable",
            "Form.elm",
            8,
            "note",
            "the type variable `extra`",
        ),
    ] {
        let called = remove_field(fixture, file, at(line, 6), name);
        assert_holds(&called.answer, "not possible");
        assert_holds(&called.answer, reason);
        let source = format!("tests/fixture-fields/{fixture}/src");
        for entry in fs::read_dir(Path::new(REPO).join(source)).unwrap() {
            called.assert_unchanged(entry.unwrap().file_name().to_str().unwrap());
        }
    }
    // Another field that uses the variable keeps it in use, and so does the base of an
    // extensible record
    for (place, name) in [(at(6, 6), "result"), (at(20, 10), "label")] {
        let kept = remove_field("remove-field-type-variable", "Form.elm", place, name);
        assert_holds(&kept.answer, "Successfully");
        kept.assert_builds();
    }
}

const VARIANTS: &str = "TestRemoveVariant.elm";

fn on_variants(tool: &str, arguments: Value) -> Called {
    Called::on("fixture", tool, VARIANTS, arguments)
}

#[test]
fn a_variant_is_removed_with_all_that_only_it_needs() {
    let todo = r#"Debug.todo "FIXME: Variant Removal: Blue""#;
    // What the answer says, what the file holds no more, and what it holds then
    for (name, line, said, gone, left) in [
        // Without a use
        ("Unused", 19, "Removed", r"\| Unused", ""),
        // A value somewhere, which becomes Debug.todo
        ("Blue", 18, "Debug.todo", r"\| Blue", todo),
        // With its branch
        ("Red", 16, "pattern", r"(?m)[=|] Red|^\s+Red\s*->", ""),
        // With an argument and its four branches
        (
            "TextMsg",
            28,
            "Removed",
            r"(?m)[=|] TextMsg|^\s+TextMsg\s",
            "",
        ),
        // With the wildcard that covered nothing else
        (
            "Off",
            97,
            "Removed",
            r"\| Off|case toggle of(?s:.*)_ ->",
            "",
        ),
    ] {
        let variant = with(at(line, 6), json!({ "variant_name": name }));
        let called = on_variants("elm_remove_variant", variant);
        assert_has(&called.original(VARIANTS), gone);
        assert_holds(&called.answer, "Successfully");
        assert_holds(&called.answer, said);
        let text = called.read(VARIANTS);
        assert_lacks(&text, gone);
        assert_holds(&text, left);
        called.assert_builds();
    }
}

#[test]
fn the_uses_of_a_variant_are_told_and_the_only_one_of_a_type_stays() {
    let prepare = |line: u32| on_variants("elm_prepare_remove_variant", at(line, 6)).answer;
    assert_has(
        &prepare(19),
        r"^Variant: Unused \(4/4 in type Color\)\nOther variants: \[Red, Green, Blue\]\nUsages: 0\nCan remove: Yes\n",
    );
    assert_holds(
        &prepare(18),
        "Constructor usages (replaced with Debug.todo): 1\n",
    );
    assert_holds(&prepare(34), "Can remove: No (only variant)");
    let only = with(at(34, 6), json!({ "variant_name": "OnlyOne" }));
    let refused = on_variants("elm_remove_variant", only);
    assert_holds(
        &refused.answer,
        "Reason: No file was changed. Cannot remove the only variant from a type\n\nOther variants",
    );
}

#[test]
fn a_variant_is_added_to_a_type_without_a_case_and_to_one_whose_cases_get_a_branch() {
    let pending = json!({ "type_name": "Status", "new_variant_name": "Pending" });
    let prepared = on_variants("elm_prepare_add_variant", pending.clone());
    assert_holds(
        &prepared.answer,
        "Type: Status\nNew variant: Pending\nExisting variants: [Active, Inactive]\n",
    );
    let pending = on_variants("elm_add_variant", pending);
    assert_holds(&pending.read(VARIANTS), "| Inactive\n    | Pending\n");
    pending.assert_builds();

    let error = json!({ "type_name": "Message", "new_variant_name": "ErrorMsg" });
    let error = on_variants("elm_add_variant", error);
    let text = error.read(VARIANTS);
    assert_holds(&text, "| SystemMsg\n    | ErrorMsg\n");
    let todo = r#"Debug.todo "Handle ErrorMsg""#;
    assert_eq!(text.matches(todo).count(), 2, "{text}");
    error.assert_builds();
}

#[test]
fn code_actions_are_listed_and_applied_and_one_that_is_not_on_the_list_is_refused() {
    let main = "Main.elm";
    let call = |tool: &str, more: Value| {
        // Without formatName in the import it is missing where it is called
        let forget = |project: &Dir| {
            let text = project.read("src/Main.elm");
            let all = "import Utils exposing (formatName, greet)";
            let text = text.replace(all, "import Utils exposing (greet)");
            project.write("src/Main.elm", text);
        };
        let here = json!({ "start_line": 50, "start_char": 36, "end_line": 50, "end_char": 36 });
        Called::after(forget, "fixture", tool, main, with(here, more))
    };
    let listed = call("elm_code_actions", json!({}));
    assert_holds(
        &listed.answer,
        "Available code actions:\n- Import formatName from Utils",
    );

    let apply = |title: &str| call("elm_apply_code_action", json!({ "action_title": title }));
    let applied = apply("Import formatName from Utils");
    assert_holds(
        &applied.answer,
        "Applied \"Import formatName from Utils\":\n",
    );
    assert_holds(
        &applied.read(main),
        "import Utils exposing (formatName, greet)\n",
    );
    applied.assert_builds();

    assert_holds(
        &apply("Nothing").answer,
        r#"Action "Nothing" not found. Available: Import formatName from Utils"#,
    );
}
