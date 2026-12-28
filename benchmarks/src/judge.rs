//! Compares what a session left with what the task asks for. Both texts are read as their syntax
//! trees, word by word, so that comments and layout are free and any other change is seen. The
//! module line and the imports can stand in any order.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::iter::successors;
use std::path::{Path, PathBuf};
use tree_sitter::Node;

use crate::checkout::Checkout;
use crate::elm::{all_in, children, is_comment, name_of, parse, Module};
use crate::tasks::{edited, Change, Edit};

/// What a session may do otherwise than the solution
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Freedom {
    None,
    /// This field can have this new name on any other record too, as can a variable that a
    /// pattern binds it to. The compiler tells which of them have to.
    Field(String, String),
    /// A branch for this variant can stand in any case, with a `Debug.todo` for its body
    Branches(String),
    /// Where the solution has a `Debug.todo` with this message, the session writes its own
    Messages(String),
    /// This function can stand anywhere in its file. What the old and the new module of it give
    /// can be imported and named in any way. Other imports can go, as the compiler tells whether
    /// the code needs them.
    Place(String, [String; 2]),
}

impl Freedom {
    /// Whether the solution is only what begins the change, and breaks the build by itself
    pub fn has_more_to_do(&self) -> bool {
        matches!(self, Self::Field(..) | Self::Branches(_))
    }
}

/// Whether a node counts as one word with all that it holds
fn is_whole(node: Node) -> bool {
    let kind = node.kind();
    node.child_count() == 0 || kind.ends_with("_constant_expr") || kind.ends_with("_qid")
}

/// Takes in the words of a node. One with a space in front tells where a part begins or ends.
fn read(node: Node, text: &str, freedom: &Freedom, words: &mut Vec<String>) {
    let own = &text[node.byte_range()];
    let word = match freedom {
        _ if is_comment(node) => return,
        Freedom::Branches(variant) if is_added_branch(node, text, variant) => return,
        Freedom::Field(from, to) if own == to && is_field(node, text) => Some(from.clone()),
        Freedom::Messages(_) => message(node, text),
        _ => None,
    };
    if let Some(word) = word.or(is_whole(node).then(|| own.to_string())) {
        return words.push(word);
    }
    words.push(format!(" {}", node.kind()));
    for child in children(node) {
        read(child, text, freedom, words);
    }
    words.push(" end".to_string());
}

fn words_of(node: Node, text: &str) -> Vec<String> {
    let mut words = Vec::new();
    read(node, text, &Freedom::None, &mut words);
    words.retain(|word| !word.starts_with(' '));
    words
}

/// A call of `Debug.todo` with a string, whatever brackets there are
fn message(node: Node, text: &str) -> Option<String> {
    let mut words = words_of(node, text);
    words.retain(|word| !["(", ")", "<|", ""].contains(&word.as_str()));
    let is_it = words.len() == 2 && words[0] == "Debug.todo" && words[1].starts_with('"');
    is_it.then(|| words.join(" "))
}

/// Whether a branch is one for this variant with a `Debug.todo` alone
fn is_added_branch(node: Node, text: &str, variant: &str) -> bool {
    let part = |name| node.child_by_field_name(name);
    let (Some(pattern), Some(body)) = (part("pattern"), part("expr")) else {
        return false;
    };
    let mut names = words_of(pattern, text).into_iter();
    let is_named = names.any(|name| name.rsplit('.').next() == Some(variant));
    node.kind() == "case_of_branch" && is_named && message(body, text).is_some()
}

/// Whether a name is that of a field, or of the variable that a record pattern in the same
/// declaration binds it to. The records of other aliases keep their fields.
fn is_field(node: Node, text: &str) -> bool {
    let above: Vec<Node> = successors(node.parent(), Node::parent).collect();
    let is_kind = |at: usize, kind| above.get(at).is_some_and(|it| it.kind().starts_with(kind));
    let is_of_alias = is_kind(0, "field_type") && is_kind(3, "type_alias_declaration");
    let is_name = |it: &Node| text[it.byte_range()] == text[node.byte_range()];
    let binds_it = |it: Node| it.kind() == "record_pattern" && children(it).iter().any(is_name);
    let declaration = above.iter().rev().nth(1);
    let is_bound = declaration.is_some_and(|it| all_in(*it).any(binds_it));
    is_whole(node) && !is_of_alias && (is_kind(0, "field") || is_bound)
}

/// A text as it is compared
struct Reading {
    module: Module,
    /// The module line and the imports in parts, so that their order is free
    head: BTreeSet<String>,
    /// The words of the code
    body: Vec<String>,
}

const END: &str = "the end of the file";

impl Reading {
    fn of(text: &str, freedom: &Freedom) -> Self {
        let module = Module::read("", text);
        let (moved, homes) = match freedom {
            Freedom::Place(function, homes) => (function.as_str(), &homes[..]),
            _ => ("", &[][..]),
        };
        let mut head: BTreeSet<String> = module.exposing.parts().collect();
        for import in &module.imports {
            if !homes.contains(&import.module) {
                head.extend(import.exposing.parts());
            }
        }
        let (tree, text) = (parse(&module.text), &module.text);
        let mut tops = children(tree.root_node());
        tops.retain(|top| !["module_declaration", "import_clause"].contains(&top.kind()));
        // What can stand anywhere is read last
        tops.sort_by_key(|top| name_of(*top).is_some_and(|it| text[it.byte_range()] == *moved));
        let mut body = Vec::new();
        for top in tops {
            read(top, text, freedom, &mut body);
        }
        body.push(END.to_string());
        Self { module, head, body }
    }

    fn next_word(&self, at: usize) -> &str {
        let mut words = self.body[at..].iter().filter(|word| !word.starts_with(' '));
        words.find(|word| !word.is_empty()).map_or(END, |word| word)
    }

    /// The modules that a word can take its name from, and that name
    fn sources<'r>(&'r self, word: &'r str) -> (BTreeSet<&'r str>, &'r str) {
        let (qualifier, name) = word.rsplit_once('.').unwrap_or(("", word));
        let is_own = qualifier.is_empty() && self.module.declares(name);
        let givers = self.module.givers(qualifier, name).into_iter();
        let others = givers.filter(|_| !is_own);
        (others.map(|import| import.module.as_str()).collect(), name)
    }
}

/// How a text differs from what is expected, or None where it has that and nothing else
fn difference(expected: &str, found: &str, freedom: &Freedom) -> Option<String> {
    let [wanted, has] = [expected, found].map(|text| Reading::of(text, freedom));
    let is_moved = matches!(freedom, Freedom::Place(..));
    let mut lacking = wanted.head.difference(&has.head);
    if let Some(part) = lacking.find(|part| !is_moved || part.starts_with("module")) {
        return Some(format!("it lacks \"{part}\""));
    }
    if let Some(part) = has.head.difference(&wanted.head).next() {
        return Some(format!("it has \"{part}\""));
    }
    let may_stand_for = |word: &str, wanted_word: &str| match freedom {
        Freedom::Messages(message) => {
            let is_ours = wanted_word == format!("Debug.todo \"{message}\"");
            is_ours && word.starts_with("Debug.todo ")
        }
        Freedom::Place(..) => {
            let (from, to) = (has.sources(word), wanted.sources(wanted_word));
            from.1 == to.1 && !from.0.is_disjoint(&to.0)
        }
        _ => false,
    };
    let mut pairs = wanted.body.iter().zip(&has.body);
    let at = pairs.position(|(wanted, word)| word != wanted && !may_stand_for(word, wanted))?;
    let (wanted, found) = (wanted.next_word(at), has.next_word(at));
    Some(match wanted == found {
        true => format!("the code at {found} belongs together otherwise"),
        false => format!("{found} stands in the place of {wanted}"),
    })
}

/// What is wrong with an Elm file, given its text in the commit and as it is now
fn compared(texts: [Option<String>; 2], edits: &[Edit], freedom: &Freedom) -> Option<String> {
    let (before, after) = match texts {
        [Some(before), Some(after)] => (before, after),
        [_, None] => return Some("is gone".to_string()),
        [None, _] => return Some("is new".to_string()),
    };
    // Where the solution leaves a file alone, only a compiler that asks for more has a say in it
    let is_free = !edits.is_empty() || freedom.has_more_to_do();
    let freedom = if is_free { freedom } else { &Freedom::None };
    let expected = edited(&before.replace("\r\n", "\n"), edits);
    let difference = difference(&expected, &after, freedom)?;
    Some(format!("is not what the task asks for: {difference}"))
}

/// All that is wrong with a checkout, but for whether it compiles. New files that are not Elm
/// are none of it.
pub fn verdict(checkout: &Checkout, change: &Change) -> Result<Vec<String>, String> {
    let root = &checkout.codebase.elm_root;
    let solved = change.solution.keys().map(|file| root.join(file));
    let files: BTreeSet<PathBuf> = solved.chain(checkout.changes()?).collect();
    let problem = |file: &PathBuf| {
        // The build tells nothing about the files of another project
        let own = file.strip_prefix(root).unwrap_or(Path::new(""));
        let own = own.to_string_lossy();
        if !own.ends_with(".elm") {
            return Some("was changed".to_string());
        }
        let edits = change.solution.get(&*own).map_or(&[][..], Vec::as_slice);
        let after = fs::read_to_string(checkout.top.join(file)).ok();
        compared([checkout.text_before(file), after], edits, &change.freedom)
    };
    let told = |file: &PathBuf| Some(format!("{} {}", file.display(), problem(file)?));
    Ok(files.iter().filter_map(told).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{tests::project, Project};
    use crate::tasks::{
        tests::{change_of, solved},
        Change,
    };

    const LIB: &str = r#"module Lib exposing (Item, State(..), badge, label)

import Dict as D
import Html as H


type alias Item =
    { label : String, size : Int }


type State
    = Open
    | Closed Item
    | Label String


label : Item -> String
label item =
    "label" ++ item.label -- the label


badge : Item -> List (H.Html msg) -> H.Html msg
badge item more =
    H.div [] (H.text "badge" :: more)
"#;

    const MAIN: &str = r#"module Main exposing (main, view)

import Dict as E
import Html as H exposing (div, text)
import Lib as L exposing (Item, State(..), badge, label)
import Other


type alias Row =
    { label : String }


main =
    H.div [] [ badge first [ text (label { label = "label", size = 1 } ++ Other.label ++ L.label first) ] ]


view : State -> Row -> String
view state row =
    case state of
        Open ->
            case row.label of
                "label" ->
                    "open"

                _ ->
                    row.label

        Closed { label, size } ->
            label

        Label name ->
            name
"#;

    const OTHER: &str = r#"module Other exposing (..)

import Lib exposing (State(..))


type alias Tag =
    { label : String, size : Int }


label : String
label =
    "label"


states =
    [ Open, Lib.Closed 1, Label (Debug.todo "later") ]


name other state =
    case ( other, state ) of
        ( Open, _ ) ->
            "open"

        ( _, Label _ ) ->
            "b"

        ( _, _ ) ->
            "c"
"#;

    const PLACE: &str = r#"module Place exposing (one)

import Html as H exposing (div)
import Lib


one : Int
one =
    1 -- one
"#;

    fn example() -> Project {
        let more = |name: &str| {
            format!("module {name} exposing (..)\n\n\nlabel : String\nlabel =\n    \"{name}\"\n")
        };
        project(&[
            ("A.elm", &more("A")),
            ("B.elm", &more("B")),
            ("Lib.elm", LIB),
            ("Main.elm", MAIN),
            ("Other.elm", OTHER),
            ("Place.elm", PLACE),
        ])
    }

    /// The verdicts on the files of a solved task, once some code in them is replaced. A line
    /// has the file, the code, what takes its place, and what tells that this is wrong.
    #[track_caller]
    fn assert_verdicts(id: &str, name: &str, cases: &str) {
        let project = example();
        let Change {
            solution, freedom, ..
        } = change_of(&project, id, name);
        for case in cases.trim().lines() {
            let unfolded = case.trim().replace("\\n", "\n");
            let (code, expected) = unfolded.split_once(" !! ").unwrap_or((&unfolded, ""));
            let (file, code) = code.split_once(": ").unwrap_or((code, ""));
            let (from, to) = code.split_once(" => ").unwrap_or_default();
            let file = format!("src/{file}.elm");
            let before = &project
                .modules
                .iter()
                .find(|it| it.file == file)
                .unwrap()
                .text;
            let edits = solution.get(&file).map_or(&[][..], Vec::as_slice);
            let after = edited(before, edits);
            assert!(after.contains(from), "{case}: not in\n{after}");
            let after = after.replacen(from, to, 1);
            let texts = [Some(before.clone()), Some(after.clone())];
            let found = compared(texts, edits, &freedom);
            let found = found.unwrap_or_default();
            assert_eq!(
                found.is_empty(),
                expected.is_empty(),
                "{case}: {found}\n{after}"
            );
            assert!(found.contains(expected), "{case}: {found}");
        }
    }

    #[test]
    fn a_renamed_function_is_judged() {
        assert_verdicts(
            "rename-shared-function",
            "label",
            r#"
            Lib
            Main
            Lib: -- the label => {- its label -}
            Lib: =\n    "label" ++ item => = "label"\n   ++ item
            Lib: import Dict as D\nimport Html as H => import Html\n  as H\nimport Dict as D
            Lib: (Item, State(..), badge, labelRenamed) => ( labelRenamed, State(..)\n    , badge, Item )
            B: module B => -- a word\nmodule B
            Lib: "label" => "labelRenamed" !! "labelRenamed" stands in the place of "label"
            Lib: item.label => item.labelRenamed !! labelRenamed stands in the place of label
            Lib: import Dict as D\n =>  !! it lacks "import Dict as D"
            Lib: import Html as H => import Html as H\nimport Set !! it has "import Set"
            Lib: badge, labelRenamed) => labelRenamed) !! it lacks "module Lib exposing (badge)"
            Main: exposing (div, text) => exposing (div, text, p) !! it has "import Html as H exposing (p)"
            Lib: labelRenamed item = => labelRenamed thing = !! thing stands in the place of item
            Main: Dict as E\nimport Html as H => Dict as H\nimport Html as E !! it lacks "import Dict as E"
            Main: Other.label => Other.labelRenamed !! Other.labelRenamed stands in
            Main: L.labelRenamed => L.label !! L.label stands in the place of L.labelRenamed
            Main: size } ->\n            label => size } ->\n            labelRenamed !! labelRenamed stands
            Main: "open"\n => "open"\n\nmore = 1\n !! is not what the task asks for
            Main: H.div [] => div [] !! div stands in the place of H.div
            B: "B"\n => "B"\n\n\nmore = 1\n !! more stands in the place of the end of the file
            A: label =\n => labelRenamed =\n !! labelRenamed stands in the place of label
            "#,
        );
    }

    #[test]
    fn a_branch_that_goes_to_another_case_is_seen() {
        // The words stay as they are, and the last two branches come to belong to the case inside
        let deeper = MAIN
            .replace("        Closed", "                Closed")
            .replace("        Label", "                Label");
        let texts = [Some(MAIN.to_string()), Some(deeper)];
        let found = compared(texts, &[], &Freedom::None).unwrap();
        assert!(
            found.ends_with("the code at Closed belongs together otherwise"),
            "{found}"
        );
    }

    #[test]
    fn a_renamed_type_is_judged() {
        assert_verdicts(
            "rename-type",
            "Item",
            r#"
            Lib
            Lib: | Closed ItemRenamed => | Closed Item !! Item stands in the place of ItemRenamed
            Lib: "label" => "" !! "" stands in the place of "label"
            "#,
        );
        let kept = "Main: view : StateRenamed => view : State !! State stands";
        assert_verdicts("rename-type", "State", kept);
    }

    #[test]
    fn a_renamed_field_is_judged() {
        assert_verdicts(
            "rename-field",
            "label",
            r#"
            Lib: item.label => item.labelRenamed
            Main: { label = "label" => { labelRenamed = "label"
            Main: { label, size } ->\n            label => { labelRenamed, size } ->\n            labelRenamed
            Main: row.label => row.labelRenamed
            Main: { label = "label" => { label = "labelRenamed" !! "labelRenamed" stands
            Main: Label name ->\n            name => Label name ->\n            label !! label stands
            Main: Row =\n    { label => Row =\n    { labelRenamed !! labelRenamed stands
            Main: Other.label => Other.labelRenamed !! Other.labelRenamed stands
            Main: (label { => (labelRenamed { !! labelRenamed stands in the place of label
            Lib: label : Item => labelRenamed : Item !! labelRenamed stands
            Lib: \nlabel item => \nlabelRenamed item !! labelRenamed stands
            Lib: badge, label) => badge, labelRenamed) !! it lacks "module Lib exposing (label)"
            Lib: { labelRenamed : String => { label : String !! label stands in the place of labelRenamed
            "#,
        );
    }

    #[test]
    fn an_added_variant_is_judged() {
        assert_verdicts(
            "add-variant",
            "State",
            r#"
            Lib
            Main:         Label => \n        AddedByBenchmark ->\n            Debug.todo "Handle it"\n\n        Label
            Main:         Label =>         L.AddedByBenchmark -> (Debug.todo <| """any\n\nmessage""") -- to do\n        Label
            Main:         Label =>         ( AddedByBenchmark\n        , _ ) ->\n            Debug.todo ("")\n        Label
            Main:         Label =>         _ ->\n            Debug.todo ""\n        Label !! _ stands in the place of Label
            Main:         Label =>         AddedByBenchmark ->\n            ""\n        Label !! AddedByBenchmark stands in
            Main:         Label =>         AddedByBenchmark ->\n            Debug.todo name\n        Label !! AddedByBenchmark stands in
            Main:         Label =>         AddedByBenchmark ->\n            Debug.todo "" ++ name\n        Label !! AddedByBenchmark stands in
            Main:         Label =>         AddedByBenchmark ->\n            Debug.log ""\n        Label !! AddedByBenchmark stands in
            Main: "open" => Debug.todo "open" !! Debug.todo stands in the place of "open"
            Main: Label name -> => Label text -> !! text stands in the place of name
            Lib:     | AddedByBenchmark\n =>  !! stands in the place of |
            Lib:     | Label String\n    | AddedByBenchmark =>     | AddedByBenchmark\n    | Label String !! AddedByBenchmark stands in the place of Label
            Lib: AddedByBenchmark\n => AddedByBenchmark Int\n !! Int stands in
            Lib: AddedByBenchmark\n => AddedByBenchmark\n\n\ntype Two = AddedByBenchmark\n !! type stands in
            "#,
        );
    }

    #[test]
    fn a_removed_variant_is_judged() {
        assert_verdicts(
            "remove-variant",
            "Open",
            r#"
            Lib
            Other
            Other: (Debug.todo "Open was removed") => Debug.todo ""
            Other: (Debug.todo "Open was removed") => (Debug.todo <| ("""gone"""))
            Other: (Debug.todo "Open was removed") => Open !! Open stands in the place of Debug.todo "Open was removed"
            Other: (Debug.todo "Open was removed") => Debug.todo message !! Debug.todo stands in
            Other: (Debug.todo "Open was removed") => Debug.todo "" 1 !! Debug.todo stands in
            Other: (Debug.todo "Open was removed"),  =>  !! Lib.Closed stands in
            Other: "later" => "soon" !! Debug.todo "soon" stands in the place of Debug.todo "later"
            Other: ( _, _ ) ->\n            "c" => _ ->\n            "c" !! stands in the place of
            Lib: import Dict as D\n =>  !! it lacks "import Dict as D"
            Main:     case state of\n =>     case state of\n        Open ->\n            ""\n\n !! Open stands in the place of Closed
            "#,
        );
        let call = r#"Other: (Debug.todo "Closed was removed") => (Debug.todo "") 1 !! Debug.todo "" stands in"#;
        assert_verdicts("remove-variant", "Closed", call);
    }

    #[test]
    fn a_moved_function_is_judged() {
        assert_verdicts(
            "move-function",
            "badge",
            r#"
            Lib
            Main
            Place
            Place: H.div [] => div []\n        -- all\n       
            Place: import Lib => import Lib as Of exposing (Item(..))
            Place: Lib.Item => Item !! Item stands in the place of Lib.Item
            Place: H.text => text !! text stands in the place of H.text
            Place: "badge" => "" !! "" stands in the place of "badge"
            Place: badge : Lib.Item -> List (H.Html msg) -> H.Html msg\n =>  !! the code at badge belongs together otherwise
            Place: 1 -- one => 2 !! 2 stands in the place of 1
            Place: (badge, one) => (one) !! it lacks "module Place exposing (badge)"
            Place: exposing (div) => exposing (div, text) !! it has "import Html as H exposing (text)"
            Lib: import Html as H\n => -- gone\n
            Main: import Dict as E\nimport Html as H exposing (div, text) => import Html as H exposing (text)
            Lib: import Html as H => import Html !! it has "import Html"
            Lib: (Item, State(..), label) => (Item, label) !! it lacks "module Lib exposing (State(..))"
            Other: import Lib exposing (State(..)) => import Lib exposing (State(..))\nimport Place !! it has "import Place"
            Lib: "label" ++ => "" ++ !! "" stands in the place of "label"
            Main: import Other => import Other\nimport Set !! it has "import Set"
            Main: Place.badge first => L.badge first !! L.badge stands in the place of Place.badge
            Main: Place.badge first => badge first !! badge stands in the place of Place.badge
            Main: Place.badge first => Place.one first !! Place.one stands in the place of Place.badge
            "#,
        );
        let project = example();
        let change = change_of(&project, "move-function", "badge");
        let judged = |file: &str, changes: &[(&str, &str)]| {
            let left = solved(&project, &change, file);
            let left = changes.iter().fold(left, |left, (from, to)| {
                assert!(left.contains(from), "{from}: not in\n{left}");
                left.replacen(from, to, 1)
            });
            let before = project.modules.iter().find(|it| it.file == file).unwrap();
            let texts = [Some(before.text.clone()), Some(left)];
            compared(texts, &change.solution[file], &change.freedom)
        };
        // A call follows its import, whatever form both have
        let bare = [
            ("import Place", "import Place exposing (badge)"),
            ("Place.badge", "badge"),
        ];
        assert_eq!(judged("src/Main.elm", &bare), None);
        let renamed = [
            ("import Place", "import Place as P"),
            ("Place.badge", "P.badge"),
        ];
        assert_eq!(judged("src/Main.elm", &renamed), None);
        let other = [
            ("import Place", "import Place\nimport Set as P"),
            ("Place.badge", "P.badge"),
        ];
        assert!(judged("src/Main.elm", &other).is_some());
        // What a module declares itself wins over what it imports
        let own = "import Place exposing (..)\n\nbadge =\n    1\n\nmain =\n    ";
        let [called, own] = ["Place.badge", "badge"].map(|call| own.to_string() + call);
        assert!(difference(&called, &own, &change.freedom).is_some());
        // The function can stand above the others too
        let place = solved(&project, &change, "src/Place.elm");
        let function = &place[place.find("badge : ").unwrap()..];
        let above = [
            (function, ""),
            ("one : Int", &format!("{function}\n\none : Int")),
        ];
        assert_eq!(judged("src/Place.elm", &above), None);
        let twice = [("one : Int", &*format!("{function}\n\none : Int"))];
        assert!(judged("src/Place.elm", &twice).is_some());
    }

    #[test]
    fn a_file_that_comes_or_goes_is_a_problem() {
        let (from, to, text) = (10, 11, "2".to_string());
        let edits = [Edit { from, to, text }];
        let compared = |before: Option<&str>, after: Option<&str>| {
            let texts = [before, after].map(|text| text.map(String::from));
            compared(texts, &edits, &Freedom::None)
        };
        assert_eq!(compared(Some("-- 1\n\na = 1"), None).unwrap(), "is gone");
        assert_eq!(compared(None, Some("a = 2")).unwrap(), "is new");
        // Edits have their places in the text with the lines of Unix
        for before in ["-- 1\n\na = 1\n", "-- 1\r\n\r\na = 1\r\n"] {
            assert_eq!(compared(Some(before), Some("a =\r\n    2")), None);
            assert!(compared(Some(before), Some("a = 1")).is_some());
        }
    }
}
