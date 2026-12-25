//! The imports that a stretch of a module relies on, cut down to what it
//! uses. A function that moves to another module takes them along.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::RangeInclusive;

use serde::Serialize;
use tree_sitter::{Node, Tree};

use super::{ExposingInfo, ImportInfo, Workspace};
use crate::module_header;

/// An import that a stretch relies on, cut down to what the stretch uses
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct UsedImport {
    pub module: String,
    /// What the stretch qualifies the module's names with: the module's own
    /// name, or an alias
    pub qualifiers: BTreeSet<String>,
    /// What the stretch takes from the module by a bare name, as an exposing
    /// list writes it: `name`, `Type`, `Type(..)` or `(|.)`. `..` where the
    /// index does not know what the module declares, so that all of it comes.
    pub exposing: BTreeSet<String>,
    /// Where the stretch writes a qualifier of the module's names, with the
    /// dot behind it
    pub qualified_at: Vec<Written>,
}

/// A stretch of a line, its columns counted in bytes
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Written {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

/// What a stretch of a module uses that it does not declare itself
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct UsedNames {
    /// The imports that it relies on
    pub imports: Vec<UsedImport>,
    /// What it uses of the rest of its module, as an exposing list writes it
    pub own: BTreeSet<String>,
}

/// What a name stands for where it is written
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Role {
    Value,
    /// A variant, or the constructor of a record that a type alias names
    Constructor,
    Type,
    Operator,
}

/// A name that the stretch uses, with the module or alias written before it
#[derive(Debug)]
pub(super) struct Use {
    /// The module or alias written before the name, with the place of it and its dot
    pub(super) qualifier: Option<(String, Written)>,
    pub(super) name: String,
    pub(super) role: Role,
}

/// What a module declares at its top
#[derive(Debug, Default)]
pub(super) struct Declarations {
    /// Functions, values and ports
    values: HashSet<String>,
    /// Each custom type with its variants
    types: HashMap<String, Vec<String>>,
    aliases: HashSet<String>,
    /// Each operator in its parentheses, as `(|.)`
    operators: HashSet<String>,
}

impl Declarations {
    fn of(tree: &Tree, source: &str) -> Self {
        let text = |node: Node| source[node.byte_range()].to_string();
        let first = |node: Node, kind: &str| {
            let mut cursor = node.walk();
            let found = node
                .children(&mut cursor)
                .find(|child| child.kind() == kind);
            found.map(text)
        };
        let mut declarations = Declarations::default();
        let root = tree.root_node();
        let mut cursor = root.walk();
        for node in root.children(&mut cursor) {
            match node.kind() {
                "value_declaration" => {
                    let left = node.child_by_field_name("functionDeclarationLeft");
                    if let Some(name) = left.and_then(|left| first(left, "lower_case_identifier")) {
                        declarations.values.insert(name);
                    }
                }
                "port_annotation" => {
                    declarations
                        .values
                        .extend(first(node, "lower_case_identifier"));
                }
                "type_alias_declaration" => {
                    declarations
                        .aliases
                        .extend(first(node, "upper_case_identifier"));
                }
                "type_declaration" => {
                    let mut cursor = node.walk();
                    let variants = node
                        .children(&mut cursor)
                        .filter(|child| child.kind() == "union_variant")
                        .filter_map(|variant| first(variant, "upper_case_identifier"))
                        .collect();
                    if let Some(name) = first(node, "upper_case_identifier") {
                        declarations.types.insert(name, variants);
                    }
                }
                "infix_declaration" => {
                    if let Some(operator) = first(node, "operator_identifier") {
                        declarations.operators.insert(format!("({})", operator));
                    }
                }
                _ => {}
            }
        }
        declarations
    }

    /// What a module of the core that every module imports exposes, where
    /// the index does not know the core: `Basics`, which every module
    /// imports with all it exposes, and the custom types that `Maybe` and
    /// `Result` give with their variants
    fn core(module: &str) -> Option<Self> {
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let set = |list: &[&str]| names(list).into_iter().collect::<HashSet<_>>();
        let types = |types: &[(&str, &[&str])]| {
            types
                .iter()
                .map(|(name, variants)| (name.to_string(), names(variants)))
                .collect()
        };
        match module {
            "Basics" => Some(Declarations {
                values: set(&[
                    "toFloat",
                    "round",
                    "floor",
                    "ceiling",
                    "truncate",
                    "max",
                    "min",
                    "compare",
                    "not",
                    "xor",
                    "modBy",
                    "remainderBy",
                    "negate",
                    "abs",
                    "clamp",
                    "sqrt",
                    "logBase",
                    "e",
                    "pi",
                    "cos",
                    "sin",
                    "tan",
                    "acos",
                    "asin",
                    "atan",
                    "atan2",
                    "degrees",
                    "radians",
                    "turns",
                    "toPolar",
                    "fromPolar",
                    "isNaN",
                    "isInfinite",
                    "identity",
                    "always",
                    "never",
                ]),
                types: types(&[
                    ("Int", &[]),
                    ("Float", &[]),
                    ("Order", &["LT", "EQ", "GT"]),
                    ("Bool", &["True", "False"]),
                    ("Never", &[]),
                ]),
                aliases: HashSet::new(),
                operators: set(&[
                    "(+)", "(-)", "(*)", "(/)", "(//)", "(^)", "(==)", "(/=)", "(<)", "(>)",
                    "(<=)", "(>=)", "(&&)", "(||)", "(++)", "(<|)", "(|>)", "(<<)", "(>>)",
                ]),
            }),
            "Maybe" => Some(Declarations {
                types: types(&[("Maybe", &["Just", "Nothing"])]),
                ..Declarations::default()
            }),
            "Result" => Some(Declarations {
                types: types(&[("Result", &["Ok", "Err"])]),
                ..Declarations::default()
            }),
            _ => None,
        }
    }

    /// The item of an exposing list that brings `name`, used as `role`,
    /// from this module, if the module declares it
    pub(super) fn item_for(&self, name: &str, role: Role) -> Option<String> {
        match role {
            Role::Value => self.values.contains(name).then(|| name.to_string()),
            Role::Operator => self.operators.contains(name).then(|| name.to_string()),
            Role::Type => (self.types.contains_key(name) || self.aliases.contains(name))
                .then(|| name.to_string()),
            Role::Constructor => self
                .types
                .iter()
                .find(|(_, variants)| variants.iter().any(|variant| variant == name))
                .map(|(type_name, _)| format!("{}(..)", type_name))
                .or_else(|| self.aliases.contains(name).then(|| name.to_string())),
        }
    }
}

/// The names that the nodes use, and the names that they bind to a value:
/// parameters, the names in patterns and the functions of a `let`
fn collect<'a>(node: Node<'a>, source: &str, uses: &mut Vec<Use>, bound: &mut HashSet<String>) {
    let text = |node: Node| source[node.byte_range()].to_string();
    match node.kind() {
        "value_qid" | "upper_case_qid" => {
            uses.extend(use_of(node, source));
            return;
        }
        "operator_identifier" => {
            uses.push(Use {
                qualifier: None,
                name: format!("({})", text(node)),
                role: Role::Operator,
            });
            return;
        }
        "record_base_identifier" => {
            uses.push(Use {
                qualifier: None,
                name: text(node),
                role: Role::Value,
            });
            return;
        }
        "lower_pattern" => {
            bound.insert(text(node));
        }
        "function_declaration_left" => {
            let in_let = node
                .parent()
                .and_then(|declaration| declaration.parent())
                .is_some_and(|parent| parent.kind() == "let_in_expr");
            let name = node
                .named_child(0)
                .filter(|name| name.kind() == "lower_case_identifier");
            if let Some(name) = name.filter(|_| in_let) {
                bound.insert(text(name));
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect(child, source, uses, bound);
    }
}

/// The use that a `value_qid` or an `upper_case_qid` writes: a name, with the
/// module or alias written before it, if any
pub(super) fn use_of(node: Node, source: &str) -> Option<Use> {
    let last = node.named_child(u32::try_from(node.named_child_count().checked_sub(1)?).ok()?)?;
    let written = &source[node.start_byte()..last.start_byte()];
    let qualifier = written.trim_end_matches('.');
    let role = match node.kind() {
        "value_qid" => Role::Value,
        _ if node
            .parent()
            .is_some_and(|parent| parent.kind() == "type_ref") =>
        {
            Role::Type
        }
        _ => Role::Constructor,
    };
    // A qualified name has no space in it, so it lies on one line
    let start = node.start_position();
    let place = Written {
        line: start.row,
        start: start.column,
        end: start.column + written.len(),
    };
    Some(Use {
        qualifier: (!qualifier.is_empty()).then(|| (qualifier.to_string(), place)),
        name: source[last.byte_range()].to_string(),
        role,
    })
}

/// Whether `import` lets a file write `qualifier.name`
pub(super) fn qualifies(import: &ImportInfo, qualifier: &str) -> bool {
    match &import.alias {
        Some(alias) => alias == qualifier,
        None => import.module_name == qualifier,
    }
}

impl Workspace {
    /// What the declarations starting on `lines` of the file whose text is
    /// `source` use and do not declare: the imports that they rely on, each
    /// cut down to what they use of it, and the rest of the file's own
    /// declarations that they use. A name that they bind, and a name that
    /// every module imports, are none of these.
    pub fn used_names(&self, tree: &Tree, source: &str, lines: RangeInclusive<usize>) -> UsedNames {
        let imports = module_header::imports(tree, source);
        let own = Declarations::of(tree, source);
        let mut uses = Vec::new();
        let mut bound = HashSet::new();
        let root = tree.root_node();
        let mut cursor = root.walk();
        let declarations: Vec<Node> = root
            .children(&mut cursor)
            .filter(|declaration| lines.contains(&declaration.start_position().row))
            .collect();
        for declaration in &declarations {
            collect(*declaration, source, &mut uses, &mut bound);
        }
        // The names that the stretch declares itself, which a recursive function uses
        let stretch_names: HashSet<&str> = declarations
            .iter()
            .filter_map(|declaration| {
                declaration.child_by_field_name("name").or_else(|| {
                    declaration
                        .child_by_field_name("functionDeclarationLeft")
                        .and_then(|left| left.named_child(0))
                })
            })
            .map(|name| &source[name.byte_range()])
            .collect();
        let mut own_used = BTreeSet::new();

        // What each imported module declares, read once
        let mut known: HashMap<&str, Option<Declarations>> = HashMap::new();
        for import in &imports {
            known
                .entry(import.module_name.as_str())
                .or_insert_with(|| self.declarations_of(&import.module_name));
        }

        let mut used: BTreeMap<String, UsedImport> = BTreeMap::new();
        let mut add = |module: &str, qualifier: Option<&(String, Written)>, items: Vec<String>| {
            let import = used
                .entry(module.to_string())
                .or_insert_with(|| UsedImport {
                    module: module.to_string(),
                    ..UsedImport::default()
                });
            if let Some((qualifier, place)) = qualifier {
                import.qualifiers.insert(qualifier.clone());
                import.qualified_at.push(*place);
            }
            import.exposing.extend(items);
        };

        for Use {
            qualifier,
            name,
            role,
        } in &uses
        {
            let declared = |import: &ImportInfo| known[import.module_name.as_str()].as_ref();
            match qualifier {
                Some(written) => {
                    let qualifier = &written.0;
                    let named: Vec<&ImportInfo> = imports
                        .iter()
                        .filter(|import| qualifies(import, qualifier))
                        .collect();
                    // Of the modules that the qualifier names, those that declare the name
                    let declaring: Vec<&ImportInfo> = named
                        .iter()
                        .copied()
                        .filter(|import| {
                            declared(import).is_some_and(|d| d.item_for(name, *role).is_some())
                        })
                        .collect();
                    let from = if declaring.is_empty() {
                        named
                    } else {
                        declaring
                    };
                    for import in from {
                        add(&import.module_name, Some(written), Vec::new());
                    }
                }
                None => {
                    let local = *role == Role::Value && bound.contains(name);
                    if local || stretch_names.contains(name.as_str()) {
                        continue;
                    }
                    if let Some(item) = own.item_for(name, *role) {
                        own_used.insert(item);
                        continue;
                    }
                    let mut found = false;
                    let mut unknown = Vec::new();
                    for import in &imports {
                        let items = match (&import.exposing, declared(import)) {
                            (ExposingInfo::All, Some(declarations)) => {
                                declarations.item_for(name, *role).into_iter().collect()
                            }
                            (ExposingInfo::All, None) => {
                                unknown.push(import);
                                Vec::new()
                            }
                            (ExposingInfo::Explicit(items), declarations) => {
                                listed(items, name, *role, declarations)
                            }
                        };
                        if !items.is_empty() {
                            found = true;
                            add(&import.module_name, None, items);
                        }
                    }
                    // Where no module that the index knows has it, it can come with everything of one it does not
                    if !found {
                        for import in unknown {
                            add(&import.module_name, None, vec!["..".to_string()]);
                        }
                    }
                }
            }
        }
        UsedNames {
            imports: used
                .into_values()
                .map(|import| UsedImport {
                    exposing: fewest(import.exposing),
                    ..import
                })
                .collect(),
            own: fewest(own_used),
        }
    }

    /// What the module named `module` declares, if the index knows the
    /// module: one of the project's, or one of a package's. What a module of
    /// the core that every module imports exposes, where the index does not
    /// know the core.
    pub(super) fn declarations_of(&self, module: &str) -> Option<Declarations> {
        if let Some(found) = self.modules.get(module) {
            let uri = tower_lsp::lsp_types::Url::from_file_path(&found.path).ok()?;
            let tree = self.type_checker.get_tree(uri.as_str())?;
            let source = self.type_checker.get_source(uri.as_str())?;
            return Some(Declarations::of(tree, source));
        }
        let Some(path) = self.external_modules.get(module) else {
            return Declarations::core(module);
        };
        let source = std::fs::read_to_string(path).ok()?;
        let tree = self.parser.parse(&source)?;
        Some(Declarations::of(&tree, &source))
    }
}

/// The items without those that another one brings: everything brings all,
/// and a type with its variants brings the type
fn fewest(items: BTreeSet<String>) -> BTreeSet<String> {
    if items.contains("..") {
        return BTreeSet::from(["..".to_string()]);
    }
    let open: HashSet<String> = items
        .iter()
        .filter_map(|item| item.strip_suffix("(..)").map(str::to_string))
        .collect();
    items
        .into_iter()
        .filter(|item| !open.contains(item))
        .collect()
}

/// The items of an explicit exposing list that bring `name`, used as
/// `role`. A variant comes with the type that the list exposes with its
/// variants and that declares it, or, where the module is unknown, with each
/// type that the list exposes so.
pub(super) fn listed(
    items: &[String],
    name: &str,
    role: Role,
    declarations: Option<&Declarations>,
) -> Vec<String> {
    let has = |item: &str| items.iter().any(|listed| listed == item);
    let open = |item: &str| has(&format!("{}(..)", item));
    let found = match role {
        Role::Value | Role::Operator => has(name).then(|| name.to_string()),
        Role::Type => (has(name) || open(name)).then(|| name.to_string()),
        Role::Constructor => match declarations {
            Some(declarations) => declarations
                .item_for(name, role)
                .filter(|item| has(item) || (!item.ends_with("(..)") && open(item))),
            None => {
                return items
                    .iter()
                    .filter(|item| item.ends_with("(..)") || *item == name)
                    .cloned()
                    .collect()
            }
        },
    };
    found.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn test_fewest_drops_what_another_item_brings() {
        assert_eq!(
            fewest(set(&["Shape", "Shape(..)", "area"])),
            set(&["Shape(..)", "area"])
        );
        assert_eq!(fewest(set(&["..", "area"])), set(&[".."]));
    }

    #[test]
    fn test_a_list_brings_a_variant_with_its_type() {
        let source = "module Shapes exposing (..)\n\n\ntype Shape\n    = Circle Float\n\n\ntype alias Box =\n    { side : Float }\n\n\ninfix left 5 (|.) = keep\n\n\nkeep a b =\n    a\n";
        let tree = crate::parser::parse_elm(source).unwrap();
        let declarations = Declarations::of(&tree, source);
        let items = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let listed_as = |list: &[&str], name: &str, role: Role| {
            listed(&items(list), name, role, Some(&declarations))
        };

        assert_eq!(
            listed_as(&["Shape(..)"], "Circle", Role::Constructor),
            ["Shape(..)"]
        );
        // The type alone brings no variant
        assert!(listed_as(&["Shape"], "Circle", Role::Constructor).is_empty());
        assert_eq!(listed_as(&["Shape(..)"], "Shape", Role::Type), ["Shape"]);
        // A record alias is its own constructor
        assert_eq!(listed_as(&["Box"], "Box", Role::Constructor), ["Box"]);
        assert_eq!(
            listed_as(&["(|.)", "keep"], "(|.)", Role::Operator),
            ["(|.)"]
        );
        // Where the module is unknown, each type that the list opens can hold the variant
        assert_eq!(
            listed(
                &items(&["A(..)", "B(..)", "c"]),
                "V",
                Role::Constructor,
                None
            ),
            ["A(..)", "B(..)"]
        );
    }

    #[test]
    fn test_used_names_are_cut_down_to_what_the_function_uses() {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            temp_dir.path().join("elm.json"),
            r#"{ "source-directories": ["src"] }"#,
        )
        .unwrap();
        fs::write(src.join("Shapes.elm"), "module Shapes exposing (..)\n\n\ntype Shape\n    = Circle Float\n    | Square Float\n\n\narea : Shape -> Float\narea _ =\n    1\n").unwrap();
        fs::write(src.join("Types.elm"), "module Types exposing (User, name)\n\n\ntype alias User =\n    { name : String }\n\n\nname : User -> String\nname =\n    .name\n").unwrap();
        let source = [
            "module Source exposing (describe)",
            "",
            "import Shapes exposing (..)",
            "import Types as T exposing (User)",
            "",
            "",
            "label : String -> String",
            "label s =",
            "    s",
            "",
            "",
            "describe : User -> Shapes.Shape -> String",
            "describe user shape =",
            "    case shape of",
            "        Circle area ->",
            "            label (T.name user) ++ String.fromFloat area",
            "",
            "        _ ->",
            "            describe user (Square 1)",
            "",
        ]
        .join("\n");
        fs::write(src.join("Source.elm"), &source).unwrap();
        let mut workspace = Workspace::new(temp_dir.path().to_path_buf());
        workspace.initialize().unwrap();

        let tree = crate::parser::parse_elm(&source).unwrap();
        let used = workspace.used_names(&tree, &source, 11..=19);
        // `area` is bound by the pattern, not the function of Shapes, and describe calls itself
        assert_eq!(
            used.imports,
            [
                UsedImport {
                    module: "Shapes".to_string(),
                    qualifiers: set(&["Shapes"]),
                    exposing: set(&["Shape(..)"]),
                    qualified_at: vec![Written {
                        line: 11,
                        start: 19,
                        end: 26
                    }],
                },
                UsedImport {
                    module: "Types".to_string(),
                    qualifiers: set(&["T"]),
                    exposing: set(&["User"]),
                    qualified_at: vec![Written {
                        line: 15,
                        start: 19,
                        end: 21
                    }],
                },
            ]
        );
        assert_eq!(used.own, set(&["label"]));
    }
}
