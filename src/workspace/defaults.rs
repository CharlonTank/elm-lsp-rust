//! What every Elm module has without a line for it: the default imports of the
//! compiler, and the names and operators that these give it bare.

use std::sync::LazyLock;

use super::{ExposingInfo, ImportInfo, Namespace};

/// The default imports, as a module would write them
pub(super) static DEFAULT_IMPORTS: LazyLock<Vec<ImportInfo>> = LazyLock::new(|| {
    let import = |module: &str, alias: Option<&str>, exposing| ImportInfo {
        module_name: module.to_string(),
        alias: alias.map(str::to_string),
        exposing,
    };
    let listed = |items: &[&str]| {
        let items = items.iter().map(|item| item.to_string());
        ExposingInfo::Explicit(items.collect())
    };
    vec![
        import("Basics", None, ExposingInfo::All),
        import("List", None, listed(&["List", "(::)"])),
        import("Maybe", None, listed(&["Maybe(..)"])),
        import("Result", None, listed(&["Result(..)"])),
        import("String", None, listed(&["String"])),
        import("Char", None, listed(&["Char"])),
        import("Tuple", None, listed(&[])),
        import("Debug", None, listed(&[])),
        import("Platform", None, listed(&["Program"])),
        import("Platform.Cmd", Some("Cmd"), listed(&["Cmd"])),
        import("Platform.Sub", Some("Sub"), listed(&["Sub"])),
    ]
});

/// The values that they give, all of them of Basics
const VALUES: &[&str] = &[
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
];

/// The types that they give, by their modules
const TYPES: &[(&str, &[&str])] = &[
    ("Basics", &["Int", "Float", "Bool", "Order", "Never"]),
    ("List", &["List"]),
    ("Maybe", &["Maybe"]),
    ("Result", &["Result"]),
    ("String", &["String"]),
    ("Char", &["Char"]),
    ("Platform", &["Program"]),
    ("Platform.Cmd", &["Cmd"]),
    ("Platform.Sub", &["Sub"]),
];

/// The variants that they give, those of one type together, by their modules
const VARIANTS: &[(&str, &[&str])] = &[
    ("Basics", &["True", "False"]),
    ("Maybe", &["Just", "Nothing"]),
    ("Result", &["Ok", "Err"]),
    ("Basics", &["LT", "EQ", "GT"]),
];

pub(super) const DEFAULT_OPERATORS: &[&str] = &[
    "+", "-", "*", "/", "//", "^", "==", "/=", "<", ">", "<=", ">=", "&&", "||", "++", "<|", "|>",
    "<<", ">>", "::",
];

/// Whether every module imports this one without a line for it
pub(super) fn is_default_import(module: &str) -> bool {
    DEFAULT_IMPORTS.iter().any(|it| it.module_name == module)
}

/// The module that gives every other a name bare. This list tells it where the
/// core package is not at hand.
pub(super) fn default_home(namespace: Namespace, name: &str) -> Option<&'static str> {
    let home_in = |lists: &[(&'static str, &[&str])]| {
        let mut lists = lists.iter();
        Some(lists.find(|(_, names)| names.contains(&name))?.0)
    };
    match namespace {
        Namespace::Value => VALUES.contains(&name).then_some("Basics"),
        Namespace::Type => home_in(TYPES),
        Namespace::Constructor => home_in(VARIANTS),
    }
}

/// Whether the default imports give every module the name bare
pub(super) fn is_default_name(namespace: Namespace, name: &str) -> bool {
    default_home(namespace, name).is_some()
}

/// All the variants of the core library's type that has this variant, in the
/// module where the name says which one declares it
pub(super) fn core_variants(module: Option<&str>, variant: &str) -> Option<Vec<String>> {
    let mut types = VARIANTS.iter();
    let (_, variants) = types.find(|(home, variants)| {
        module.is_none_or(|module| module == *home) && variants.contains(&variant)
    })?;
    Some(variants.iter().map(|variant| variant.to_string()).collect())
}
