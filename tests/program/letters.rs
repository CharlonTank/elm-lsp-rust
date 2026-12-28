//! Letters outside ASCII, in names and in front of them. A column counts bytes, of which such
//! a letter has more than one.

use serde_json::json;

use crate::support::{assert_has, assert_holds, assert_lines, Client, Dir};

#[test]
fn a_rename_lands_on_its_symbol_on_a_line_with_other_letters_before_it() {
    let project = Dir::fixture();
    let [main, utils, own] =
        ["src/Main.elm", "src/Utils.elm", "src/Été.elm"].map(|file| project.path(file));
    // Letters of two bytes and of four in front of the name. Together they have more bytes
    // than the name has letters, so a column taken for a count of letters points past it.
    let label = "\"café 😀😀😀😀: \"";
    project.replace("src/Main.elm", "\" - Formatted: \"", label);
    let text = project.read("src/Main.elm");
    // A module whose own name holds such letters has them on its module line and in every
    // import of it
    let module = "\
module Été exposing (first, greeting, last)


first =
    1


greeting =
    2


last =
    3


été =
    last


again =
    été
";
    project.write("src/Été.elm", module);
    let import = "\n\nimport Été exposing (first, greeting, last)\n";
    project.replace("src/Types.elm", "\n\n", import);
    let client = Client::of(project.root());
    let definition = |file: &str, line: usize, character: usize| {
        let place = json!({ "file_path": file, "line": line, "character": character });
        client.call("elm_definition", place).done()
    };

    // A column that a result gives is one that a tool takes: the use behind those letters,
    // back to its definition
    let format_name = json!({ "file_path": utils, "line": 6, "character": 0 });
    let uses = client.call("elm_references", format_name).done();
    let line = text.lines().position(|line| line.contains("café"));
    let line = line.unwrap();
    let place = format!("{main}:{}:", line + 1);
    let column = uses.lines().find_map(|use_| use_.strip_prefix(&place));
    let column = column.unwrap_or_else(|| panic!("no {place} in\n{uses}"));
    let found = definition(&main, line, column.parse().unwrap());
    assert_has(&found, &format!(r"{}:\d+:0", regex::escape(&utils)));
    // A column inside a letter of two bytes means that letter: the second byte of the last
    // letter of the use of été
    assert_holds(&definition(&own, 20, 8), &format!("{own}:16:0"));

    let renamed = client.rename_format_name(project.root(), "formatName", "shout");
    renamed.done();
    let used = format!("{label} ++ shout model.user.name");
    assert_holds(&project.read("src/Main.elm"), &used);

    let welcome = json!({
        "file_path": own,
        "line": 7,
        "character": 0,
        "old_name": "greeting",
        "newName": "welcome",
    });
    client.call("elm_rename_function", welcome).done();
    let head = "module Été exposing (first, last, welcome)";
    assert_lines(&project.read("src/Été.elm"), head);
    let import = "import Été exposing (first, last, welcome)";
    assert_lines(&project.read("src/Types.elm"), import);
}

#[test]
fn the_uses_of_a_variant_that_starts_with_such_a_letter_are_found() {
    let project = Dir::fixture();
    // ÀÉté holds the variant's name behind a letter of two bytes, and is another variant
    let text = r#"module Saison exposing (Saison(..), nom)


type Saison
    = Été
    | Hiver
    | Automne


nom : Saison -> String
nom saison =
    case saison of
        Été ->
            "été"

        Hiver ->
            "hiver"

        Automne ->
            "automne"


type Durée
    = ÀÉté


durée : Durée
durée =
    ÀÉté
"#;
    project.write("src/Saison.elm", text);
    let client = Client::of(project.root());
    let file = project.path("src/Saison.elm");
    let summer = json!({ "file_path": file, "line": 4, "character": 6, "variant_name": "Été" });

    let preview = client.call("elm_prepare_remove_variant", summer.clone());
    let preview = preview.done();
    assert_has(&preview, r"^Variant: Été \(1/3 in type Saison\)");
    let uses = "Pattern usages (auto-removable): 1\nCan remove: Yes";
    assert_lines(&preview, uses);
    client.call("elm_remove_variant", summer).done();
    let left = text.replace("    = Été\n    | Hiver\n", "    = Hiver\n");
    let left = left.replace("        Été ->\n            \"été\"\n\n", "");
    assert_eq!(project.read("src/Saison.elm"), left);
    client.assert_compiles(&file);
}

#[test]
fn a_function_and_a_variant_take_a_name_that_starts_with_such_a_letter() {
    let project = Dir::fixture();
    // étés holds the name été, and is another function
    let text = "\
module Saison exposing (Saison(..), saison, étés)


type Saison
    = Hiver
    | Automne


saison : Saison
saison =
    Hiver


étés : Int
étés =
    2


type alias Jour =
    { nom : String }
";
    project.write("src/Saison.elm", text);
    let client = Client::of(project.root());
    let file = project.path("src/Saison.elm");
    let rename = |kind: &str, line: u32, character: u32, from: &str, to: &str| {
        let name = json!({
            "file_path": file,
            "line": line,
            "character": character,
            "old_name": from,
            "newName": to,
        });
        client.call(&format!("elm_rename_{kind}"), name)
    };

    // What is no name: nothing, two words, a letter of the wrong case, and a word that the
    // compiler keeps for itself
    let lower = "It has to start with a lower-case letter and hold only letters, digits and \
                 underscores";
    let upper = "It has to start with an upper-case letter and hold only letters, digits and \
                 underscores";
    let reserved = "It is one of Elm's reserved words";
    for (kind, line, character, from, to, why) in [
        ("function", 9, 0, "saison", "", lower),
        ("function", 9, 0, "saison", "Format Name", lower),
        ("function", 9, 0, "saison", "Été", lower),
        ("variant", 4, 6, "Hiver", "été", upper),
        ("type", 3, 5, "Saison", "saison", upper),
        ("field", 19, 6, "nom", "Nom", lower),
        ("function", 9, 0, "saison", "type", reserved),
        ("field", 19, 6, "nom", "of", reserved),
    ] {
        let refused = rename(kind, line, character, from, to).refused();
        assert_eq!(refused, format!("\"{to}\" is no name for a {kind}. {why}"));
    }
    // A new variant is named the same way. What it holds is another argument, and no part of
    // its name.
    for tool in ["elm_prepare_add_variant", "elm_add_variant"] {
        let summer =
            json!({ "file_path": file, "type_name": "Saison", "new_variant_name": "Été Int" });
        let refused = client.call(tool, summer).refused();
        let expected = format!("\"Été Int\" is no name for a variant. {upper}");
        assert_eq!(refused, expected);
    }
    assert_eq!(project.read("src/Saison.elm"), text);

    // The name of another function in the file is taken, and a name that only begins like it
    // is free
    let taken = rename("function", 9, 0, "saison", "étés");
    assert_eq!(
        taken.refused(),
        "Error: Cannot rename saison to étés: Saison already declares a function étés. \
         No file was changed"
    );
    rename("function", 9, 0, "saison", "été").done();
    rename("variant", 4, 6, "Hiver", "Été").done();
    let renamed = text.replace("saison", "été").replace("Hiver", "Été");
    assert_eq!(project.read("src/Saison.elm"), renamed);
    client.assert_compiles(&file);
}

#[test]
fn an_answer_that_quotes_source_text_with_such_letters_arrives() {
    let project = Dir::fixture();
    let text = r#"module Drinks exposing (Drink(..), favourite)


type Drink
    = Coffee
    | Tea


favourite : ( Drink, String )
favourite =
    ( Coffee, "café crème ☕" )
"#;
    project.write("src/Drinks.elm", text);
    let client = Client::of(project.root());
    // The preview quotes the line that constructs Coffee
    let file = project.path("src/Drinks.elm");
    let coffee = json!({ "file_path": file, "line": 4, "character": 6 });
    let preview = client.call("elm_prepare_remove_variant", coffee).done();
    assert_holds(&preview, "Variant: Coffee");
    assert_holds(&preview, "café crème ☕");
}

#[test]
fn a_position_past_the_end_of_a_line_with_such_letters_gets_an_answer() {
    let project = Dir::fixture();
    let text = "\
module Accents exposing (label)


label : String
label =
    \"ééééééééé\" ++ \"x\"
";
    project.write("src/Accents.elm", text);
    let client = Client::of(project.root());
    // Line 5 has 22 characters and 31 bytes. Character 25 is past its end but within its
    // length in bytes.
    let file = project.path("src/Accents.elm");
    let past = json!({ "file_path": file, "line": 5, "character": 25 });
    let answer = client.call("elm_definition", past);
    assert_eq!(answer.done(), "No definition found");
}
