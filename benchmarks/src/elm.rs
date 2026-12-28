//! What an Elm module declares, exposes, imports and names, read from its syntax tree

use std::collections::{BTreeSet, HashSet};
use std::iter::{from_fn, once, successors};
use std::ops::Range;
use tree_sitter::{Node, Parser, Tree};

/// The names that Elm tells apart: a type can be called like a variant
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Space {
    Value,
    Type,
    /// The variants of custom types, and the functions that make the records of an alias
    Constructor,
}

/// What a name does where it stands
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Its own module declares or exposes it
    Declared,
    /// An import exposes it, by the place of that import among them
    Listed(usize),
    /// A pattern names it
    Matched,
    Used,
}

/// A name that a module can declare, at one place of a text
#[derive(Debug, Clone)]
pub struct Mention {
    pub space: Space,
    pub role: Role,
    /// Where it starts with its qualifier
    pub start: usize,
    pub name: Range<usize>,
}

/// What a module line or an import exposes
#[derive(Debug, Clone, Default)]
pub struct Exposing {
    /// All that stands in front of it, as `import Html as H`
    statement: String,
    pub all: bool,
    /// As they are written, but for spaces: `view`, `Msg` or `Msg(..)`
    pub items: BTreeSet<String>,
    /// Where the list stands with the space in front of it, or would stand
    pub place: Range<usize>,
}

#[derive(Debug)]
pub struct Import {
    pub module: String,
    pub qualifier: String,
    pub exposing: Exposing,
}

/// A name with the stretch of the text that declares it
type Declared = (String, Range<usize>);

#[derive(Debug)]
pub struct Type {
    pub name: String,
    pub is_custom: bool,
    /// The variants of a custom type, or the fields of an alias that is a record, each from its
    /// name on. Any other alias has none.
    pub parts: Vec<Declared>,
}

#[derive(Debug, Default)]
pub struct Module {
    /// Its path below the root of the project
    pub file: String,
    pub text: String,
    pub name: String,
    pub exposing: Exposing,
    pub imports: Vec<Import>,
    /// The values with an annotation, each from the comment that documents it to its end
    pub functions: Vec<Declared>,
    pub types: Vec<Type>,
    pub mentions: Vec<Mention>,
    /// Every word of the code
    pub words: HashSet<String>,
    /// The fields that an extensible record asks of any record
    pub open_fields: HashSet<String>,
    values: HashSet<String>,
}

pub fn parse(text: &str) -> Tree {
    let mut parser = Parser::new();
    let set = parser.set_language(&tree_sitter_elm::LANGUAGE.into());
    set.expect("the grammar is made for this library");
    let tree = parser.parse(text, None);
    tree.expect("a parser that nobody stops comes to an end")
}

pub fn children(node: Node<'_>) -> Vec<Node<'_>> {
    node.children(&mut node.walk()).collect()
}

/// A node and all that it holds, in the order of the text
pub fn all_in(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut left = vec![node];
    from_fn(move || {
        let next = left.pop()?;
        left.extend(children(next).into_iter().rev());
        Some(next)
    })
}

pub fn is_comment(node: Node) -> bool {
    matches!(node.kind(), "line_comment" | "block_comment")
}

/// The name of what a statement at the top declares
pub fn name_of(top: Node<'_>) -> Option<Node<'_>> {
    let left = top.child_by_field_name("functionDeclarationLeft");
    left.map_or(top.child_by_field_name("name"), |left| left.child(0))
}

fn word(node: Node, text: &str) -> String {
    text[node.byte_range()].to_string()
}

impl Exposing {
    fn of(statement: Node, text: &str) -> Self {
        let list = statement.child_by_field_name("exposing");
        let before = list.and_then(|list| list.prev_sibling());
        let place = before.unwrap_or(statement).end_byte()..statement.end_byte();
        let words = text[statement.start_byte()..place.start].split_whitespace();
        let mut items = list.map_or(Vec::new(), children);
        items.retain(|item| item.kind().starts_with("exposed_"));
        let item = |item: Node| word(item, text).split_whitespace().collect();
        Self {
            statement: words.collect::<Vec<_>>().join(" "),
            all: list.is_some_and(|list| list.child_by_field_name("doubleDot").is_some()),
            items: items.into_iter().map(item).collect(),
            place,
        }
    }

    /// Whether it gives what one of these items stands for
    pub fn gives(&self, item: &str) -> bool {
        self.all || self.items.contains(item) || self.items.contains(&format!("{item}(..)"))
    }

    /// The list as it is written, or nothing for one that is empty
    pub fn shown(&self) -> String {
        let mut items: Vec<&str> = self.items.iter().map(String::as_str).collect();
        items.extend(self.all.then_some(".."));
        match items.is_empty() {
            true => String::new(),
            false => format!(" exposing ({})", items.join(", ")),
        }
    }

    /// The statement in parts, however it is laid out: without the list, and with each item alone
    pub fn parts(&self) -> impl Iterator<Item = String> + '_ {
        let items = self.items.iter().map(String::as_str);
        let items = items.chain(self.all.then_some(".."));
        let parts = items.map(|item| format!("{} exposing ({item})", self.statement));
        once(self.statement.clone()).chain(parts)
    }
}

impl Import {
    fn of(clause: Node, text: &str) -> Option<Self> {
        let name = clause.child_by_field_name("moduleName")?;
        let alias = clause.child_by_field_name("asClause");
        let alias = alias.and_then(|alias| alias.child_by_field_name("name"));
        Some(Self {
            module: word(name, text),
            qualifier: word(alias.unwrap_or(name), text),
            exposing: Exposing::of(clause, text),
        })
    }
}

impl Type {
    fn of(declaration: Node, text: &str) -> Option<Self> {
        let name = |node: Node| Some(word(node.child_by_field_name("name")?, text));
        let aliased = declaration.child_by_field_name("typeExpression");
        let alone = aliased.filter(|it| it.child_count() == 1);
        let alone = alone.and_then(|it| it.child(0));
        let holder = alone.or(aliased).unwrap_or(declaration);
        let is_extensible = holder.child_by_field_name("baseRecord").is_some();
        let part = |node: Node| {
            // The grammar counts the comments behind a variant to it
            let code = children(node).into_iter().rfind(|it| !is_comment(*it))?;
            let is_part = matches!(node.kind(), "union_variant" | "field_type") && !is_extensible;
            is_part.then_some((name(node)?, node.start_byte()..code.end_byte()))
        };
        Some(Self {
            name: name(declaration)?,
            is_custom: aliased.is_none(),
            parts: children(holder).into_iter().filter_map(part).collect(),
        })
    }
}

impl Module {
    /// Reads a module, with the ends of its lines as Unix has them. One without a module line is
    /// Main, as for the compiler.
    pub fn read(file: &str, text: &str) -> Self {
        let (mut module, text) = (Self::default(), text.replace("\r\n", "\n"));
        (module.name, module.exposing.all) = ("Main".to_string(), true);
        let tree = parse(&text);
        for top in children(tree.root_node()) {
            let mut listed = Role::Declared;
            match top.kind() {
                "module_declaration" => {
                    module.name = name_of(top).map_or(String::new(), |name| word(name, &text));
                    module.exposing = Exposing::of(top, &text);
                }
                "import_clause" => {
                    listed = Role::Listed(module.imports.len());
                    module.imports.extend(Import::of(top, &text));
                }
                _ => module.declare(top, &text),
            }
            module.name_all(top, &text, listed);
        }
        (module.file, module.text) = (file.to_string(), text);
        module
    }

    fn mention(&mut self, space: Space, role: Role, node: Node) {
        // The last part of a qualified name is the name itself
        let last = node.child(node.child_count().saturating_sub(1));
        let (start, name) = (node.start_byte(), last.unwrap_or(node).byte_range());
        self.mentions.push(Mention {
            space,
            role,
            start,
            name,
        });
    }

    /// Takes in what a statement at the top declares
    fn declare(&mut self, top: Node, text: &str) {
        let Some(name) = name_of(top) else { return };
        let mut space = Space::Value;
        match top.kind() {
            "type_declaration" | "type_alias_declaration" => {
                self.types.extend(Type::of(top, text));
                space = Space::Type;
            }
            "type_annotation" => {
                let above = top.prev_sibling().filter(|it| it.kind() == "block_comment");
                let mut below = successors(Some(top), Node::next_sibling);
                let value = below.find(|it| it.kind() == "value_declaration");
                let place = above.unwrap_or(top).start_byte()..value.unwrap_or(top).end_byte();
                self.functions.push((word(name, text), place));
            }
            _ => drop(self.values.insert(word(name, text))),
        }
        self.mention(space, Role::Declared, name);
        let parts = children(top).into_iter();
        for variant in parts.filter(|it| it.kind() == "union_variant") {
            let name = variant.child(0).unwrap_or(variant);
            self.mention(Space::Constructor, Role::Declared, name);
        }
    }

    /// Takes in what a statement at the top names, where `listed` is the role of what it
    /// exposes. A name that is bound anywhere in it counts as bound in all of it. Where that is
    /// wrong, the plan's own change does not compile.
    fn name_all(&mut self, top: Node, text: &str, listed: Role) {
        let nodes: Vec<Node> = all_in(top).collect();
        let bound = nodes.iter().filter_map(|node| match node.kind() {
            "lower_pattern" => Some(*node),
            "function_declaration_left" if node.start_byte() > top.start_byte() => node.child(0),
            _ => None,
        });
        let bound: HashSet<String> = bound.map(|node| word(node, text)).collect();
        for node in nodes {
            let (base, name) = (node.child_by_field_name("baseRecord"), node.child(0));
            let (space, role, name) = match node.kind() {
                "lower_case_identifier" | "upper_case_identifier" => {
                    self.words.insert(word(node, text));
                    continue;
                }
                "record_type" if base.is_some() => {
                    let fields = children(node).into_iter();
                    let names = fields.filter_map(|field| field.child_by_field_name("name"));
                    self.open_fields.extend(names.map(|name| word(name, text)));
                    continue;
                }
                "exposed_value" => (Space::Value, listed, name),
                "exposed_type" => (Space::Type, listed, name),
                "type_ref" => (Space::Type, Role::Used, name),
                "record_expr" => (Space::Value, Role::Used, base),
                "value_expr" => match name.map(|name| name.kind()) {
                    Some("value_qid") => (Space::Value, Role::Used, name),
                    _ => (Space::Constructor, Role::Used, name),
                },
                "union_pattern" | "nullary_constructor_argument_pattern" => {
                    (Space::Constructor, Role::Matched, name)
                }
                _ => continue,
            };
            let is_free =
                |name: &Node| space != Space::Value || !bound.contains(&word(*name, text));
            if let Some(name) = name.filter(is_free) {
                self.mention(space, role, name);
            }
        }
    }

    /// The qualifier of a mention, empty where it has none, and the name
    pub fn split(&self, mention: &Mention) -> (&str, &str) {
        let qualifier = self.text[mention.start..mention.name.start].trim_end_matches('.');
        (qualifier, &self.text[mention.name.clone()])
    }

    /// The item of an exposing list that gives a name of this module. None where the module
    /// declares no such name.
    pub fn item(&self, space: Space, name: &str) -> Option<String> {
        let mut types = self.types.iter();
        let made_by = |it: &Type| {
            let has_it = it.parts.iter().any(|(variant, _)| variant == name);
            match it.is_custom {
                true => has_it.then(|| format!("{}(..)", it.name)),
                // An alias of a record is a function as well
                false => (it.name == name && !it.parts.is_empty()).then(|| name.to_string()),
            }
        };
        match space {
            Space::Value => self.values.get(name).cloned(),
            Space::Type => types.any(|it| it.name == name).then(|| name.to_string()),
            Space::Constructor => types.find_map(made_by),
        }
    }

    pub fn declares(&self, name: &str) -> bool {
        let spaces = [Space::Value, Space::Type, Space::Constructor];
        spaces.iter().any(|space| self.item(*space, name).is_some())
    }

    pub fn has_import(&self, module: &str) -> bool {
        self.imports.iter().any(|import| import.module == module)
    }

    /// The imports that can give a name as it is written. The variants of a type can be of a
    /// package, whose names are not known.
    pub fn givers(&self, qualifier: &str, name: &str) -> Vec<&Import> {
        let is_upper = name.starts_with(char::is_uppercase);
        let lists = |item: &String| item == name || is_upper && item.ends_with("(..)");
        let gives = |import: &&Import| match qualifier {
            "" => import.exposing.all || import.exposing.items.iter().any(lists),
            _ => import.qualifier == qualifier,
        };
        self.imports.iter().filter(gives).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHAPES: &str = r#"module Shapes exposing (Id, Shape(..), Turn, area)

{-| Was once: type Old = Gone | Away
   {- and import Nested -}
-}

import Html
import Json.Decode as Decode exposing (Decoder)


type Shape
    = Circle Float -- | Commented
    | Polygon { sides : Int, length : Float }
    | Dot


type alias Point =
    { x : Float, y : Float, label : { text : String } }


type alias Named a =
    { a | title : String, at : { x : Int } }


type alias Turn =
    { from : String } -> { to : String }


type alias Id =
    Int


port out : String -> Cmd msg


area : Shape -> { r | wide : Float } -> Float
area shape =
    case shape of
        Circle radius ->
            Basics.pi * radius

        _ ->
            let
                hidden : Int
                hidden =
                    1
            in
            Decode.size "area hidden" { shape | x = hidden }.x


bare =
    area
"#;

    fn names(parts: &[(String, Range<usize>)]) -> Vec<&str> {
        parts.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// The mentions of one role as they are written, without the spaces of names
    fn written(module: &Module, role: Role) -> Vec<&str> {
        let mentions = module.mentions.iter().filter(|it| it.role == role);
        let texts = mentions.map(|it| &module.text[it.start..it.name.end]);
        texts.collect()
    }

    #[test]
    fn a_module_is_read_for_what_it_declares() {
        let module = Module::read("src/Shapes.elm", SHAPES);
        assert_eq!(module.name, "Shapes");
        assert_eq!(names(&module.functions), ["area"]);
        let types = module.types.iter();
        let types = types.map(|it| (it.name.as_str(), it.is_custom, names(&it.parts)));
        assert_eq!(
            types.collect::<Vec<_>>(),
            [
                ("Shape", true, vec!["Circle", "Polygon", "Dot"]),
                ("Point", false, vec!["x", "y", "label"]),
                // It stands for every record with its fields, and a function is no record
                ("Named", false, vec![]),
                ("Turn", false, vec![]),
                ("Id", false, vec![]),
            ]
        );
        let open = ["title", "at", "wide"].map(str::to_string);
        assert_eq!(module.open_fields, open.into());
        let mut words = ["text", "sides", "from", "x", "area", "Circle"].iter();
        assert!(words.all(|word| module.words.contains(*word)));
        assert!(!module.words.contains("Commented"));
        let script = Module::read("notes.elm", "main = 1");
        assert!(script.name == "Main" && script.exposing.all);
    }

    #[test]
    fn a_declaration_goes_from_its_first_word_to_its_last() {
        let module = Module::read("src/Shapes.elm", SHAPES);
        let shape = &module.types[0].parts;
        let shown = |at: usize| &module.text[shape[at].1.clone()];
        assert_eq!(shown(0), "Circle Float");
        assert_eq!(shown(1), "Polygon { sides : Int, length : Float }");
        let documented = SHAPES.replace("area : Shape", "{-| How large.\n-}\narea : Shape");
        let module = Module::read("src/Shapes.elm", &documented);
        let area = &module.text[module.functions[0].1.clone()];
        assert!(area.starts_with("{-| How large."), "{area}");
        assert!(area.ends_with("{ shape | x = hidden }.x"), "{area}");
    }

    #[test]
    fn a_module_gives_what_its_line_exposes() {
        let module = Module::read("src/Shapes.elm", SHAPES);
        let gives = |space, name| {
            module
                .item(space, name)
                .map(|it| module.exposing.gives(&it))
        };
        for (space, name, expected) in [
            (Space::Value, "area", Some(true)),
            (Space::Value, "bare", Some(false)),
            (Space::Value, "hidden", None),
            (Space::Type, "Point", Some(false)),
            (Space::Constructor, "Dot", Some(true)),
            (Space::Constructor, "Point", Some(false)),
            (Space::Constructor, "Id", None),
        ] {
            assert_eq!(gives(space, name), expected, "{name}");
        }
        for (line, expected) in [("Email, make", false), ("Email(..)", true), ("..", true)] {
            let text = format!("module Email exposing\n    ({line})\n\ntype Email = Plain\n");
            let module = Module::read("src/Email.elm", &text);
            let item = module.item(Space::Constructor, "Plain").unwrap();
            assert_eq!(module.exposing.gives(&item), expected, "{line}");
        }
        assert!(["area", "bare", "Shape", "Dot"]
            .iter()
            .all(|name| module.declares(name)));
        assert!(!module.declares("hidden") && !module.declares("shape"));
    }

    #[test]
    fn a_name_is_told_from_a_local_one_a_field_and_a_comment() {
        let module = Module::read("src/Shapes.elm", SHAPES);
        assert_eq!(written(&module, Role::Listed(1)), ["Decoder"]);
        assert_eq!(written(&module, Role::Matched), ["Circle"]);
        let mut used = written(&module, Role::Used);
        assert_eq!(used.iter().filter(|it| **it == "Shape").count(), 1);
        used.retain(|it| !it.starts_with(char::is_uppercase) || it.contains('.'));
        assert_eq!(used, ["Basics.pi", "Decode.size", "area"]);
        let declared = written(&module, Role::Declared);
        assert_eq!(declared[..4], ["Id", "Shape", "Turn", "area"]);
        assert_eq!(declared[4..8], ["Shape", "Circle", "Polygon", "Dot"]);
        assert_eq!(declared[12..], ["out", "area", "area", "bare"]);
        let mut mentions = module.mentions.iter().map(|it| module.split(it));
        assert!(mentions.any(|it| it == ("Decode", "size")));
    }

    #[test]
    fn an_import_has_its_qualifier_and_its_parts() {
        let text = "module A exposing (..)\r\n\r\nimport Maybe as M\r\nimport Json.Decode exposing\r\n  (Decoder, Value(..), (|=))\r\n";
        let module = Module::read("src/A.elm", text);
        let [maybe, decode] = &module.imports[..] else {
            panic!("{:?}", module.imports)
        };
        assert_eq!(
            (maybe.module.as_str(), maybe.qualifier.as_str()),
            ("Maybe", "M")
        );
        assert_eq!(decode.qualifier, "Json.Decode");
        let parts = maybe.exposing.parts().chain(decode.exposing.parts());
        let expected = [
            "import Maybe as M",
            "import Json.Decode",
            "import Json.Decode exposing ((|=))",
            "import Json.Decode exposing (Decoder)",
            "import Json.Decode exposing (Value(..))",
        ];
        assert_eq!(parts.collect::<Vec<_>>(), expected);
        assert_eq!(
            decode.exposing.shown(),
            " exposing ((|=), Decoder, Value(..))"
        );
        assert!(module.exposing.all && !decode.exposing.all && !module.text.contains('\r'));
    }

    #[test]
    fn an_import_gives_what_it_lists_and_what_has_its_qualifier() {
        let text = "module A exposing (..)\n\nimport B exposing (one, Two(..))\nimport C as D\nimport E as D exposing (..)\n";
        let module = Module::read("src/A.elm", text);
        let givers = |qualifier, name| {
            let givers = module.givers(qualifier, name).into_iter();
            givers
                .map(|import| import.module.clone())
                .collect::<Vec<_>>()
                .concat()
        };
        for (qualifier, name, expected) in [
            ("", "one", "BE"),
            ("", "two", "E"),
            // It can be a variant of B.Two
            ("", "Three", "BE"),
            ("B", "two", "B"),
            ("D", "one", "CE"),
            ("C", "one", ""),
        ] {
            assert_eq!(givers(qualifier, name), expected, "{qualifier} {name}");
        }
    }

    #[test]
    fn a_name_in_letters_outside_ascii_is_read_whole() {
        let text = "module Café.Salle exposing (État(..), libellé)\n\nimport Données.Clés as Clés\n\ntype État = Ouverte | Fermée\n\nlibellé : État -> String\nlibellé état = Clés.ouvre état\n";
        let module = Module::read("src/Café/Salle.elm", text);
        assert_eq!(
            (module.name.as_str(), names(&module.functions)),
            ("Café.Salle", vec!["libellé"])
        );
        assert_eq!(names(&module.types[0].parts), ["Ouverte", "Fermée"]);
        assert_eq!(
            written(&module, Role::Used),
            ["État", "String", "Clés.ouvre"]
        );
    }
}
